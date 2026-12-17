//! Small port of the `RobotFileParser` surface used by `authorleads.runner`.
//!
//! It preserves CPython's grouping, first matching user-agent group, first
//! matching rule, empty `Disallow`, and integer-only `Crawl-delay` behavior.

#[derive(Debug, Clone, Default)]
struct Entry {
    agents: Vec<String>,
    rules: Vec<Rule>,
    crawl_delay: Option<u64>,
}

#[derive(Debug, Clone)]
struct Rule {
    path: String,
    allowed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RobotsRules {
    entries: Vec<Entry>,
    default_entry: Option<Entry>,
    checked: bool,
}

impl RobotsRules {
    pub fn parse<I, S>(lines: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut parsed = Self {
            checked: true,
            ..Self::default()
        };
        let mut entry = Entry::default();
        let mut state = 0;

        for raw in lines {
            let line = raw.as_ref();
            if line.is_empty() {
                if state == 1 {
                    entry = Entry::default();
                    state = 0;
                } else if state == 2 {
                    parsed.add(entry);
                    entry = Entry::default();
                    state = 0;
                }
            }
            let line = line.split_once('#').map_or(line, |(head, _)| head).trim();
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            let value = percent_decode(value.trim());
            match name.as_str() {
                "user-agent" => {
                    if state == 2 {
                        parsed.add(entry);
                        entry = Entry::default();
                    }
                    entry.agents.push(value);
                    state = 1;
                }
                "allow" | "disallow" if state != 0 => {
                    let allowed = name == "allow" || value.is_empty();
                    entry.rules.push(Rule {
                        path: quote_path(&value),
                        allowed,
                    });
                    state = 2;
                }
                "crawl-delay" if state != 0 => {
                    entry.crawl_delay = value.trim().parse().ok();
                    state = 2;
                }
                _ => {}
            }
        }
        if state == 2 {
            parsed.add(entry);
        }
        parsed
    }

    fn add(&mut self, entry: Entry) {
        if entry.agents.iter().any(|agent| agent == "*") {
            if self.default_entry.is_none() {
                self.default_entry = Some(entry);
            }
        } else {
            self.entries.push(entry);
        }
    }

    pub fn can_fetch(&self, user_agent: &str, url: &str) -> bool {
        if !self.checked {
            return false;
        }
        let path = quote_path(&percent_decode(&url_path(url)));
        let agent = user_agent
            .split('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        self.entries
            .iter()
            .find(|entry| applies(entry, &agent))
            .or(self.default_entry.as_ref())
            .map_or(true, |entry| {
                entry
                    .rules
                    .iter()
                    .find(|rule| rule.path == "*" || path.starts_with(&rule.path))
                    .map_or(true, |rule| rule.allowed)
            })
    }

    pub fn crawl_delay(&self, user_agent: &str) -> Option<u64> {
        if !self.checked {
            return None;
        }
        let agent = user_agent
            .split('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        self.entries
            .iter()
            .find(|entry| applies(entry, &agent))
            .or(self.default_entry.as_ref())
            .and_then(|entry| entry.crawl_delay)
    }
}

fn applies(entry: &Entry, user_agent: &str) -> bool {
    entry
        .agents
        .iter()
        .any(|agent| agent == "*" || user_agent.contains(&agent.to_ascii_lowercase()))
}

fn url_path(url: &str) -> String {
    let path = if let Some((_, rest)) = url.split_once("://") {
        let path_start = rest.find('/').unwrap_or(rest.len());
        if path_start == rest.len() {
            let suffix = rest.find(['?', '#']).map(|i| &rest[i..]).unwrap_or("");
            return format!("/{suffix}");
        }
        &rest[path_start..]
    } else {
        url
    };
    if path.is_empty() {
        "/".to_string()
    } else {
        path.to_string()
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(a), Some(b)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(a * 16 + b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn quote_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_cpython_group_and_first_rule_order() {
        let rules = RobotsRules::parse([
            "User-agent: AuthorLeads",
            "Disallow: /private",
            "Allow: /private/public",
            "",
            "User-agent: *",
            "Disallow: /",
        ]);
        assert!(!rules.can_fetch("AuthorLeads/0.1", "https://example.com/private/public"));
        assert!(!rules.can_fetch("OtherBot/1", "https://example.com/"));
    }

    #[test]
    fn parses_default_crawl_delay_and_empty_disallow() {
        let rules = RobotsRules::parse([
            "User-agent: *",
            "Crawl-delay: 12",
            "Disallow:",
            "",
            "User-agent: AuthorLeads",
            "Crawl-delay: 1.5",
        ]);
        assert_eq!(rules.crawl_delay("OtherBot"), Some(12));
        assert_eq!(rules.crawl_delay("AuthorLeads/0.1"), None);
        assert!(rules.can_fetch("OtherBot", "https://example.com/anything"));
    }
}
