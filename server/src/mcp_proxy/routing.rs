//! Lossless, stateless addressing for proxied MCP content. Only the scheme
//! (or the `skill://` prefix) is used for routing. Parsing a URL and serializing
//! it again would change some source identifiers and break manifest lookups.

use crate::bootstrap::valid_alias;
use iri_string::{template::UriTemplateStr, types::IriStr, validate};
use rmcp::model::{
    ContentBlock, ErrorData, MetaObject, Prompt, PromptMessage, Resource, ResourceContents,
    ResourceTemplate, Skill, SkillResources,
};

const SKILL: &str = "skill://";

fn invalid_uri() -> ErrorData {
    ErrorData::invalid_params("Invalid or unsupported resource URI", None)
}

/// Check source identifiers on both surfaces, including those returned by a
/// peer. A template must have a literal scheme, independent of its expansion.
pub(super) fn validate_uri(uri: &str, template: bool) -> Result<(), ErrorData> {
    let (scheme, _) = uri.split_once(':').ok_or_else(invalid_uri)?;
    if scheme.eq_ignore_ascii_case("ui")
        || (scheme.eq_ignore_ascii_case("skill") && !uri.starts_with(SKILL))
    {
        return Err(invalid_uri());
    }
    if template {
        validate::scheme(scheme).map_err(|_| invalid_uri())?;
        UriTemplateStr::new(uri).map_err(|_| invalid_uri())?;
    } else {
        IriStr::new(uri).map_err(|_| invalid_uri())?;
    }
    Ok(())
}

fn qualify_uri(alias: &str, uri: &str) -> String {
    match uri.strip_prefix(SKILL) {
        Some(path) => format!("{SKILL}{alias}/{path}"),
        None => format!("{alias}+{uri}"),
    }
}

pub(super) fn route_uri(uri: &str, template: bool) -> Result<(&str, String), ErrorData> {
    let (alias, original) = if let Some(path) = uri.strip_prefix(SKILL) {
        let (alias, suffix) = path.split_once('/').ok_or_else(invalid_uri)?;
        (alias, format!("{SKILL}{suffix}"))
    } else {
        let (alias, original) = uri.split_once('+').ok_or_else(invalid_uri)?;
        if original.starts_with(SKILL) {
            return Err(invalid_uri());
        }
        (alias, original.to_owned())
    };
    if !valid_alias(alias) {
        return Err(invalid_uri());
    }
    validate_uri(&original, template)?;
    Ok((alias, original))
}

fn invalid_name() -> ErrorData {
    ErrorData::invalid_params("Invalid prompt name", None)
}

pub(super) fn validate_name(name: &str) -> Result<(), ErrorData> {
    if name.trim().is_empty() || name.contains(char::is_control) {
        return Err(invalid_name());
    }
    Ok(())
}

pub(super) fn route_name(name: &str) -> Result<(&str, &str), ErrorData> {
    let (alias, original) = name.split_once("__").ok_or_else(invalid_name)?;
    if !valid_alias(alias) {
        return Err(invalid_name());
    }
    validate_name(original)?;
    Ok((alias, original))
}

/// Control data belongs to a single transport leg. In particular, a descriptor
/// must not enable an Apps view, propagate tracing baggage, or claim a task.
pub(super) fn filter_meta(meta: &mut Option<MetaObject>) {
    if let Some(fields) = meta {
        fields.retain(|key, _| {
            !matches!(
                key.split('/').next(),
                Some(
                    "io.modelcontextprotocol"
                        | "mcp"
                        | "ui"
                        | "openai"
                        | "traceparent"
                        | "tracestate"
                        | "baggage"
                        | "progressToken"
                )
            )
        });
        if fields.is_empty() {
            *meta = None;
        }
    }
}

fn immediate_child(parent: &str, uri: &str) -> bool {
    let path = |s: &str| s.find(['?', '#']).unwrap_or(s.len());
    let parent = &parent[..path(parent)];
    let parent = parent.strip_suffix('/').unwrap_or(parent);
    let Some(child) = uri[..path(uri)]
        .strip_prefix(parent)
        .and_then(|s| s.strip_prefix('/'))
    else {
        return false;
    };
    let leaf = child.strip_suffix('/').unwrap_or(child);
    // Keep the spelling sent to the peer. Only compare path separators and
    // dot segments here, without interpreting escaped data as a local path.
    let leaf = leaf.to_ascii_lowercase().replace("%2e", ".");
    !matches!(leaf.as_str(), "" | "." | "..")
        && !leaf.contains('/')
        && !leaf.contains("%2f")
        && !leaf.contains("%5c")
}

/// The callback checks the original identifier against the source's feature
/// grants and the current caller. Only the aggregate endpoint rewrites
/// identifiers. JS and isolated Apps endpoints use source identifiers.
pub(super) struct Mapper<'a, F> {
    pub alias: &'a str,
    pub preserve_identifiers: bool,
    pub allow: F,
}

impl<F, Fut> Mapper<'_, F>
where
    F: Fn(&'static str, String) -> Fut,
    Fut: Future<Output = bool>,
{
    async fn check(&self, method: &'static str, id: &str) -> Result<(), ErrorData> {
        if !(self.allow)(method, id.to_owned()).await {
            return Err(super::denied());
        }
        Ok(())
    }

    async fn map_uri(
        &self,
        uri: &mut String,
        method: &'static str,
        template: bool,
    ) -> Result<(), ErrorData> {
        validate_uri(uri, template)?;
        self.check(method, uri).await?;
        if !self.preserve_identifiers {
            *uri = qualify_uri(self.alias, uri);
        }
        Ok(())
    }

    async fn resource(&self, item: &mut Resource) -> Result<(), ErrorData> {
        if item.is_directory() {
            self.check("resources/directory/read", &item.uri).await?;
        }
        self.map_uri(&mut item.uri, "resources/read", false).await?;
        filter_meta(&mut item.meta);
        Ok(())
    }

    pub async fn resources(&self, items: &mut Vec<Resource>) {
        for mut item in std::mem::take(items) {
            if self.check("resources/list", &item.uri).await.is_ok()
                && self.resource(&mut item).await.is_ok()
            {
                items.push(item);
            }
        }
    }

    pub async fn directory(&self, parent: &str, items: &mut Vec<Resource>) {
        for mut item in std::mem::take(items) {
            if immediate_child(parent, &item.uri) && self.resource(&mut item).await.is_ok() {
                items.push(item);
            }
        }
    }

    pub async fn templates(&self, items: &mut Vec<ResourceTemplate>) {
        for mut item in std::mem::take(items) {
            if self
                .check("resources/templates/list", &item.uri_template)
                .await
                .is_ok()
                && self
                    .map_uri(&mut item.uri_template, "resources/read", true)
                    .await
                    .is_ok()
            {
                filter_meta(&mut item.meta);
                items.push(item);
            }
        }
    }

    pub async fn prompts(&self, items: &mut Vec<Prompt>) {
        for mut item in std::mem::take(items) {
            if validate_name(&item.name).is_ok()
                && self.check("prompts/list", &item.name).await.is_ok()
                && self.check("prompts/get", &item.name).await.is_ok()
            {
                if !self.preserve_identifiers {
                    item.name = format!("{}__{}", self.alias, item.name);
                }
                filter_meta(&mut item.meta);
                items.push(item);
            }
        }
    }

    pub async fn skills(&self, items: &mut Vec<Skill>) {
        for mut item in std::mem::take(items) {
            if self.check("skills/list", &item.uri).await.is_ok()
                && self.check("skills/get", &item.uri).await.is_ok()
                && self.map_skill(&mut item).await.is_ok()
            {
                items.push(item);
            }
        }
    }

    /// For a direct lookup the dispatcher already checked skills/get for
    /// `requested`. A peer may not substitute another skill in its answer.
    pub async fn skill(&self, requested: &str, item: &mut Skill) -> Result<(), ErrorData> {
        if item.uri != requested {
            return Err(invalid_uri());
        }
        self.map_skill(item).await
    }

    async fn map_skill(&self, item: &mut Skill) -> Result<(), ErrorData> {
        item.validate().map_err(|_| invalid_uri())?;
        // Validate before rewriting. A static manifest includes its entry, so
        // check every file exactly once and never expose a partial manifest.
        match &mut item.resources {
            SkillResources::Files(files) => {
                for file in files {
                    self.map_uri(&mut file.uri, "resources/read", false).await?;
                }
                if !self.preserve_identifiers {
                    item.uri = qualify_uri(self.alias, &item.uri);
                }
            }
            SkillResources::Dynamic => self.map_uri(&mut item.uri, "resources/read", false).await?,
            _ => return Err(invalid_uri()),
        }
        filter_meta(&mut item.meta);
        item.validate().map_err(|_| invalid_uri())
    }

    async fn content(&self, item: &mut ResourceContents) -> Result<(), ErrorData> {
        match item {
            ResourceContents::TextResourceContents { uri, meta, .. }
            | ResourceContents::BlobResourceContents { uri, meta, .. } => {
                self.map_uri(uri, "resources/read", false).await?;
                filter_meta(meta);
                Ok(())
            }
            _ => Err(invalid_uri()),
        }
    }

    /// Fail the whole answer when a multi-part response includes a denied
    /// resource. A partial payload would change its meaning or break a digest.
    pub async fn contents(&self, items: &mut [ResourceContents]) -> Result<(), ErrorData> {
        for item in items {
            self.content(item).await?;
        }
        Ok(())
    }

    pub async fn messages(&self, items: &mut [PromptMessage]) -> Result<(), ErrorData> {
        for item in items {
            self.block(&mut item.content).await?;
        }
        Ok(())
    }

    pub async fn block(&self, item: &mut ContentBlock) -> Result<(), ErrorData> {
        match item {
            ContentBlock::ResourceLink(link) => self.resource(link).await?,
            ContentBlock::Resource(embedded) => {
                self.content(&mut embedded.resource).await?;
                filter_meta(&mut embedded.meta);
            }
            ContentBlock::Text(text) => filter_meta(&mut text.meta),
            ContentBlock::Image(image) => filter_meta(&mut image.meta),
            ContentBlock::Audio(audio) => filter_meta(&mut audio.meta),
            _ => {
                return Err(ErrorData::internal_error("Unsupported MCP content", None));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
