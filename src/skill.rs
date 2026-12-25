//! The Agent Skill that explains this server (<https://agentskills.io>), served over MCP as the
//! extension `io.modelcontextprotocol/skills` and over HTTP below `/.well-known/agent-skills/`.
use crate::crypto::sha256_hex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

pub struct Skill {
    /// The whole `SKILL.md`.
    pub text: &'static str,
    frontmatter: Value,
}

pub static SKILL: LazyLock<Skill> = LazyLock::new(|| Skill::parse(include_str!("../SKILL.md")));

/// Reads the part of YAML the file uses: `key: value`, and one level of indented keys.
fn frontmatter(text: &str) -> Option<Value> {
    let (block, _) = text.strip_prefix("---\n")?.split_once("\n---\n")?;
    let mut out = Map::new();
    for line in block.lines() {
        let (key, value) = line.split_once(':')?;
        let value = value.trim();
        let plain = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        match key.strip_prefix("  ") {
            Some(key) => {
                let parent = out.values_mut().next_back()?.as_object_mut()?;
                parent.insert(key.to_owned(), json!(plain));
            }
            None if value.is_empty() => drop(out.insert(key.to_owned(), json!({}))),
            None => drop(out.insert(key.to_owned(), json!(plain))),
        }
    }
    Some(Value::Object(out))
}

impl Skill {
    /// Panics on a malformed file: a build defect, caught by any test.
    fn parse(text: &'static str) -> Self {
        let frontmatter = frontmatter(text).expect("SKILL.md has simple frontmatter");
        assert!(frontmatter["name"].is_string() && frontmatter["description"].is_string());
        Skill { text, frontmatter }
    }

    pub fn name(&self) -> &str {
        self.frontmatter["name"].as_str().unwrap_or_default()
    }

    pub fn description(&self) -> &str {
        self.frontmatter["description"].as_str().unwrap_or_default()
    }

    pub fn uri(&self) -> String {
        format!("skill://{}/SKILL.md", self.name())
    }

    pub fn digest(&self) -> String {
        format!("sha256:{}", sha256_hex(self.text))
    }

    /// Metadata plus a complete manifest, which hosts verify what they read against.
    pub fn entry(&self) -> Value {
        json!({
            "uri": self.uri(),
            "frontmatter": self.frontmatter,
            "resources": [{ "uri": self.uri(), "digest": self.digest(), "size": self.text.len() }],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_becomes_json() {
        let text = "---\nname: a\ndescription: b: c\nmetadata:\n  version: \"2.0\"\n  url: https://x.test/y\n---\nbody";
        let expected =
            json!({ "name": "a", "description": "b: c", "metadata": { "version": "2.0", "url": "https://x.test/y" } });
        assert_eq!(frontmatter(text), Some(expected));
        assert_eq!(SKILL.uri(), "skill://tronsave-mcp/SKILL.md");
    }
}
