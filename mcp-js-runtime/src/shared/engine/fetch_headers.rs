//! Shared by both HTTP adapters. Never resolve credentials during matching.
pub(crate) struct Target<'a> {
    pub scheme: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub methods: &'a [String],
}

impl Target<'_> {
    pub fn matches(&self, scheme: &str, host: &str, port: Option<u16>, method: &str) -> bool {
        if !self.scheme.eq_ignore_ascii_case(scheme)
            || Some(self.port) != port
            || !(self.methods.is_empty()
                || self.methods.iter().any(|m| m.eq_ignore_ascii_case(method)))
        {
            return false;
        }
        if let Some(domain) = self.host.strip_prefix("*.") {
            host.eq_ignore_ascii_case(domain)
                || host
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", domain.to_ascii_lowercase()))
        } else {
            host.eq_ignore_ascii_case(self.host)
        }
    }
}

/// Adapters expose a lower-case map (V8) or a list preserving duplicates (QuickJS).
pub(crate) trait Headers {
    fn contains(&self, key: &str) -> bool;
    fn replace(&mut self, key: String, value: String);
}

impl Headers for std::collections::HashMap<String, String> {
    fn contains(&self, key: &str) -> bool {
        self.contains_key(key)
    }
    fn replace(&mut self, key: String, value: String) {
        self.insert(key, value);
    }
}

impl Headers for Vec<(String, String)> {
    fn contains(&self, key: &str) -> bool {
        self.iter().any(|(k, _)| k.eq_ignore_ascii_case(key))
    }
    fn replace(&mut self, key: String, value: String) {
        self.retain(|(k, _)| !k.eq_ignore_ascii_case(&key));
        self.push((key, value));
    }
}

/// Call before token acquisition so caller credentials suppress OAuth work.
pub(crate) fn should_inject(headers: &impl Headers, key: &str, overwrite: bool) -> bool {
    overwrite || !headers.contains(key)
}

pub(crate) fn inject(headers: &mut impl Headers, name: &str, value: &str, overwrite: bool) -> bool {
    let key = name.to_ascii_lowercase();
    if !should_inject(headers, &key, overwrite) {
        return false;
    }
    headers.replace(key, value.to_owned());
    true
}

/// The two fetch hosts use client_secret_post. Managed MCP sessions use Basic.
pub(crate) fn client_credentials_form(
    id: &str,
    secret: &str,
    scope: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut fields = vec![
        ("grant_type", "client_credentials".to_owned()),
        ("client_id", id.to_owned()),
        ("client_secret", secret.to_owned()),
    ];
    if let Some(scope) = scope {
        fields.push(("scope", scope.to_owned()));
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn match_origin_and_method_before_injection() {
        let target = Target {
            scheme: "https",
            host: "*.example.org",
            port: 443,
            methods: &["GET".into()],
        };
        for host in ["example.org", "API.EXAMPLE.ORG"] {
            assert!(target.matches("https", host, Some(443), "get"));
            assert!(!target.matches("https", host, Some(444), "GET"));
            assert!(!target.matches("http", host, Some(443), "GET"));
            assert!(!target.matches("https", host, Some(443), "POST"));
        }
        assert!(!target.matches("https", "badexample.org", Some(443), "GET"));
    }
    #[test]
    fn both_representations_honor_overrides() {
        fn check(headers: &mut impl Headers) {
            assert!(inject(headers, "X-Key", "caller", false));
            assert!(!inject(headers, "x-key", "unused", false));
            assert!(inject(headers, "X-KEY", "operator", true));
        }
        let mut list = vec![];
        let mut map = std::collections::HashMap::new();
        check(&mut list);
        check(&mut map);
        assert_eq!(list, vec![("x-key".to_string(), "operator".to_string())]);
        assert_eq!(
            list.into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
            map
        );
    }
}
