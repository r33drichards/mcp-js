use super::*;
use iri_string::{spec::UriSpec, template::simple_context::SimpleContext};
use rmcp::model::{DIRECTORY_MIME_TYPE, ErrorCode, Role, SkillFrontmatter, SkillResource};
use serde_json::json;
use std::future::{Ready, ready};

fn mapper(
    preserve_identifiers: bool,
) -> Mapper<'static, impl Fn(&'static str, String) -> Ready<bool>> {
    Mapper {
        alias: "east",
        preserve_identifiers,
        allow: |method, id: String| {
            ready(!matches!(
                (method, id.as_str()),
                (
                    "resources/read",
                    "docs://private" | "skill://review/references/checklist.md"
                ) | ("resources/list", "docs://hidden")
                    | ("prompts/get", "private")
            ))
        },
    }
}

#[test]
fn routes_without_looking_up_a_catalog_or_normalizing_identifiers() {
    for (original, expected) in [
        ("docs://readme", "east+docs://readme"),
        ("file:///a%20b", "east+file:///a%20b"),
        ("memo:insights", "east+memo:insights"),
        (
            "svn+ssh://Example.org:22/A/../x%2fy?key=a+b#X",
            "east+svn+ssh://Example.org:22/A/../x%2fy?key=a+b#X",
        ),
        ("skill://review/SKILL.md", "skill://east/review/SKILL.md"),
        (
            "skill://acme/review/references/a.md",
            "skill://east/acme/review/references/a.md",
        ),
    ] {
        assert_eq!(qualify_uri("east", original), expected);
        let (source, restored) = route_uri(expected, false).unwrap();
        assert_eq!((source, restored.as_str()), ("east", original));
    }
    assert_eq!(
        route_name("west-2__review__all").unwrap(),
        ("west-2", "review__all")
    );
}

#[test]
fn rejects_unqualified_ambiguous_and_reserved_addresses() {
    for uri in [
        "docs://readme",
        "docs://a+b:page",
        "east+skill://review/SKILL.md",
        "east+Skill://review/SKILL.md",
        "east+skill:review",
        "skill://review",
        "skill://east%2Freview/SKILL.md",
        "ui://east/reports",
        "east+UI://reports",
        "East+docs://readme",
        "east+foo%12:bar",
        "east+file:///a%ZZb",
        "east+//relative",
        "east+docs://{id}",
        "east+docs://readme\n",
    ] {
        assert_eq!(
            route_uri(uri, false).unwrap_err().code,
            ErrorCode::INVALID_PARAMS,
            "{uri}"
        );
    }
    for name in [
        "review",
        "__review",
        "0west__review",
        "west__",
        "west__a\nb",
    ] {
        assert!(route_name(name).is_err());
    }
}

#[tokio::test]
async fn template_expansion_preserves_the_source_and_escaped_arguments() {
    let mut templates = vec![
        ResourceTemplate::new("{scheme}://pages/{id}", "dynamic scheme"),
        ResourceTemplate::new("wiki://pages/{id", "invalid expression"),
        ResourceTemplate::new("wiki://pages/{id}{?lang}", "wiki"),
    ];
    mapper(false).templates(&mut templates).await;
    assert_eq!(templates.len(), 1);
    let exposed = &templates[0].uri_template;
    assert_eq!(exposed, "east+wiki://pages/{id}{?lang}");
    assert_eq!(
        route_uri(exposed, true).unwrap().1,
        "wiki://pages/{id}{?lang}"
    );

    let mut args = SimpleContext::new();
    args.insert("id", "A/B+% C");
    args.insert("lang", "a&b");
    let expanded = UriTemplateStr::new(exposed)
        .unwrap()
        .expand::<UriSpec, _>(&args)
        .unwrap()
        .to_string();
    assert_eq!(
        route_uri(&expanded, false).unwrap(),
        ("east", "wiki://pages/A%2FB%2B%25%20C?lang=a%26b".into())
    );
}

#[tokio::test]
async fn list_checks_metadata_and_read_access_with_original_identifiers() {
    let meta: MetaObject = serde_json::from_value(json!({
        "example.com/version": 2, "baggage":"private", "ui":{"resourceUri":"ui://ignored"},
        "io.modelcontextprotocol/subscriptionId": 3
    }))
    .unwrap();
    for js in [false, true] {
        let mut items = vec![
            Resource::new("docs://hidden", "hidden"),
            Resource::new("docs://private", "private"),
            Resource::new("ui://ignored", "ui"),
            Resource::new("docs://readme", "readme")
                .with_size(12)
                .with_meta(meta.clone()),
        ];
        mapper(js).resources(&mut items).await;
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].uri,
            if js {
                "docs://readme"
            } else {
                "east+docs://readme"
            }
        );
        assert_eq!(items[0].size, Some(12));
        assert_eq!(json!(items[0].meta), json!({"example.com/version":2}));
    }
}

const ENTRY: &str = "skill://review/SKILL.md";
const CHECKLIST: &str = "skill://review/references/checklist.md";

fn skill() -> Skill {
    Skill::new(
        ENTRY,
        SkillFrontmatter::new("review", "Review code").with_field("license", "MIT"),
        SkillResources::Files(vec![
            SkillResource::from_bytes(ENTRY, b"entry"),
            SkillResource::from_bytes(CHECKLIST, b"checklist"),
        ]),
    )
}

#[tokio::test]
async fn skills_preserve_bytes_frontmatter_and_manifest_integrity() {
    let west = Mapper {
        alias: "west",
        preserve_identifiers: false,
        allow: |_, _| ready(true),
    };
    let mut listed = vec![skill()];
    west.skills(&mut listed).await;
    let mut direct = skill();
    west.skill(ENTRY, &mut direct).await.unwrap();
    assert_eq!(listed, [direct.clone()]);
    assert_eq!(direct.frontmatter, skill().frontmatter);
    assert_eq!(direct.uri, "skill://west/review/SKILL.md");
    let SkillResources::Files(files) = direct.resources else {
        panic!()
    };
    assert_eq!(files[0].uri, direct.uri);
    assert_eq!(files[1].uri, "skill://west/review/references/checklist.md");
    files[1].verify(b"checklist").unwrap();
}

#[tokio::test]
async fn denied_and_invalid_static_skills_are_hidden_with_no_partial_manifest() {
    let mut invalid = skill();
    invalid.resources = SkillResources::Files(vec![]);
    let mut dynamic = skill();
    dynamic.uri = "file:///docs/review/SKILL.md".into();
    dynamic.resources = SkillResources::Dynamic;
    for js in [false, true] {
        let east = mapper(js);
        let mut listed = vec![skill(), invalid.clone(), dynamic.clone()];
        east.skills(&mut listed).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].resources, SkillResources::Dynamic);
        assert_eq!(
            listed[0].uri,
            if js {
                "file:///docs/review/SKILL.md"
            } else {
                "east+file:///docs/review/SKILL.md"
            }
        );
        assert_eq!(
            east.skill(ENTRY, &mut skill()).await.unwrap_err().code,
            ErrorCode(-32001)
        );
        assert!(east.skill(ENTRY, &mut invalid.clone()).await.is_err());
        assert!(east.skill(ENTRY, &mut dynamic.clone()).await.is_err());
    }
}

#[tokio::test]
async fn directory_contains_only_authorized_immediate_children() {
    let mut items = vec![
        Resource::new(ENTRY, "outside"),
        Resource::new(CHECKLIST, "denied"),
        Resource::new("skill://review/references/sub/file", "descendant"),
        Resource::new("skill://review/references/%2E.", "parent"),
        Resource::new("skill://review/references/sub", "sub").with_mime_type(DIRECTORY_MIME_TYPE),
    ];
    mapper(false)
        .directory("skill://review/references/", &mut items)
        .await;
    assert_eq!(items.len(), 1);
    assert!(items[0].is_directory());
    assert_eq!(items[0].uri, "skill://east/review/references/sub");
}

#[tokio::test]
async fn every_read_block_and_prompt_reference_requires_read_permission() {
    let east = mapper(false);
    let mut blocks = vec![
        ResourceContents::text("hello", "docs://readme"),
        ResourceContents::blob("AQI=", "memo:binary").with_mime_type("application/octet-stream"),
    ];
    east.contents(&mut blocks).await.unwrap();
    assert_eq!(json!(blocks[0])["uri"], "east+docs://readme");
    assert_eq!(
        json!(blocks[1]),
        json!({"uri":"east+memo:binary","blob":"AQI=","mimeType":"application/octet-stream"})
    );
    assert!(
        east.contents(&mut [
            ResourceContents::text("hello", "docs://readme"),
            ResourceContents::text("secret", "docs://private"),
        ])
        .await
        .is_err()
    );

    let mut prompts = vec![
        Prompt::new("review", Some("review"), None),
        Prompt::new("private", Some("hidden"), None),
    ];
    east.prompts(&mut prompts).await;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "east__review");
    let mut messages = vec![
        PromptMessage::new(
            Role::User,
            ContentBlock::resource_link(Resource::new("docs://readme", "guide")),
        ),
        PromptMessage::new(Role::Assistant, ContentBlock::embedded_text(ENTRY, "entry")),
    ];
    east.messages(&mut messages).await.unwrap();
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(json!(messages[0])["content"]["uri"], "east+docs://readme");
    assert_eq!(
        json!(messages[1])["content"]["resource"]["uri"],
        "skill://east/review/SKILL.md"
    );
    for denied in [
        ContentBlock::resource_link(Resource::new("docs://private", "private")),
        ContentBlock::embedded_text("docs://private", "secret"),
    ] {
        assert!(
            east.messages(&mut [PromptMessage::new(Role::User, denied)])
                .await
                .is_err()
        );
    }
}
