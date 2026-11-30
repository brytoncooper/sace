//! File-format detection and per-format dispatch (partition, projection, validation).

use crate::infra::Infra;
use crate::part::{Issue, Part};
use crate::{json, toml, yaml};

/// A supported config file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Strict JSON (`.json`).
    Json,
    /// JSON with comments and trailing commas (`.jsonc`, `tsconfig*.json`, `jsconfig*.json`).
    Jsonc,
    /// TOML 1.0 (`.toml`).
    Toml,
    /// YAML 1.2 (`.yaml`, `.yml`).
    Yaml,
    /// An operational / infra file (`Dockerfile`, `Makefile`, shell, `.env.example`, ...).
    Infra(Infra),
}

impl Format {
    /// Generated lockfiles that are never imported (huge, machine-written, never hand-edited).
    pub const GENERATED: [&'static str; 2] = ["package-lock.json", "npm-shrinkwrap.json"];

    /// Format of the file at repo-relative `path`, or `None` when this adapter does not own it.
    pub fn for_path(path: &str) -> Option<Self> {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let lower = name.to_ascii_lowercase();
        if Self::GENERATED.contains(&lower.as_str()) {
            return None;
        }
        let ext = lower.rsplit_once('.').map(|(_, e)| e);
        match ext {
            Some("jsonc") => Some(Self::Jsonc),
            Some("json") if lower.starts_with("tsconfig") || lower.starts_with("jsconfig") => {
                Some(Self::Jsonc)
            }
            Some("json") => Some(Self::Json),
            Some("toml") => Some(Self::Toml),
            Some("yaml" | "yml") => Some(Self::Yaml),
            Some("sh" | "bash") => Some(Self::Infra(Infra::Shell)),
            Some("mk") => Some(Self::Infra(Infra::Makefile)),
            Some("dockerfile") => Some(Self::Infra(Infra::Dockerfile)),
            _ => match lower.as_str() {
                "dockerfile" => Some(Self::Infra(Infra::Dockerfile)),
                n if n.starts_with("dockerfile.") => Some(Self::Infra(Infra::Dockerfile)),
                "makefile" | "gnumakefile" => Some(Self::Infra(Infra::Makefile)),
                ".gitignore" | ".dockerignore" => Some(Self::Infra(Infra::Gitignore)),
                ".editorconfig" => Some(Self::Infra(Infra::Editorconfig)),
                n if [".env.example", ".env.sample", ".env.template"]
                    .iter()
                    .any(|s| n == *s || n.ends_with(s)) =>
                {
                    Some(Self::Infra(Infra::Dotenv))
                }
                _ => None,
            },
        }
    }

    /// Short format name (also the container kind).
    pub fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Jsonc => "jsonc",
            Self::Toml => "toml",
            Self::Yaml => "yaml",
            Self::Infra(Infra::Dockerfile) => "dockerfile",
            Self::Infra(Infra::Makefile) => "makefile",
            Self::Infra(Infra::Shell) => "shell",
            Self::Infra(Infra::Dotenv) => "dotenv",
            Self::Infra(Infra::Gitignore) => "gitignore",
            Self::Infra(Infra::Editorconfig) => "editorconfig",
        }
    }

    /// Lossless partition of `text`, or `None` when it does not parse.
    pub fn partition(self, text: &str) -> Option<Vec<Part>> {
        match self {
            Self::Json => json::partition(text, false),
            Self::Jsonc => json::partition(text, true),
            Self::Toml => toml::partition(text),
            Self::Yaml => yaml::partition(text),
            Self::Infra(i) => Some(i.analyze(text).0),
        }
    }

    /// The import partition: [`Self::partition`], or ONE whole-file `document` part when the file
    /// does not parse (so it still round-trips byte for byte), or no part for an empty file.
    pub fn parts(self, text: &str) -> Vec<Part> {
        if text.is_empty() {
            return Vec::new();
        }
        self.partition(text)
            .unwrap_or_else(|| vec![Part::new("document", "(document)", "text", 0, text.len())])
    }

    /// Every validation issue of the whole file `text`.
    pub fn check(self, text: &str) -> Vec<Issue> {
        match self {
            Self::Json => json::check(text, false),
            Self::Jsonc => json::check(text, true),
            Self::Toml => toml::check(text),
            Self::Yaml => yaml::check(text),
            Self::Infra(i) => i.analyze(text).1,
        }
    }

    /// Projected bodies of the container's members, in order: the stored bodies, except that
    /// JSON member commas are normalised so adding / deleting members keeps the file valid.
    pub fn project(self, bodies: &[&str]) -> Vec<String> {
        match self {
            Self::Json => json::fix_commas(bodies, false),
            Self::Jsonc => json::fix_commas(bodies, true),
            Self::Toml | Self::Yaml | Self::Infra(_) => {
                bodies.iter().map(ToString::to_string).collect()
            }
        }
    }

    /// Leading comment lines of a symbol body, markers stripped and joined (the symbol `doc`).
    pub fn doc(self, body: &str) -> String {
        let mut out: Vec<&str> = Vec::new();
        for line in body.lines() {
            let t = line.trim();
            if t.is_empty() && out.is_empty() {
                continue;
            }
            let stripped = match self {
                Self::Json | Self::Jsonc => t
                    .strip_prefix("//")
                    .or_else(|| t.strip_prefix("/*").map(|r| r.trim_end_matches("*/"))),
                Self::Infra(Infra::Editorconfig) => {
                    t.strip_prefix('#').or_else(|| t.strip_prefix(';'))
                }
                Self::Infra(Infra::Shell) if t.starts_with("#!") => Some(""),
                Self::Toml | Self::Yaml | Self::Infra(_) => t.strip_prefix('#'),
            };
            match stripped {
                Some(text) if !text.trim().is_empty() => out.push(text.trim()),
                Some(_) => {}
                None => break,
            }
        }
        out.join(" ")
    }
}
