use std::collections::BTreeSet;
use std::collections::HashMap;

use anyhow::bail;
use prost::Message;

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ProtoFlagInfo {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(bool, optional, tag = "2")]
    pub has_negative_flag: Option<bool>,
    #[prost(string, optional, tag = "3")]
    pub documentation: Option<String>,
    #[prost(string, repeated, tag = "4")]
    pub commands: Vec<String>,
    #[prost(string, optional, tag = "5")]
    pub abbreviation: Option<String>,
    #[prost(bool, optional, tag = "6")]
    pub allows_multiple: Option<bool>,
    #[prost(string, repeated, tag = "7")]
    pub effect_tags: Vec<String>,
    #[prost(string, repeated, tag = "8")]
    pub metadata_tags: Vec<String>,
    #[prost(string, optional, tag = "9")]
    pub documentation_category: Option<String>,
    #[prost(bool, optional, tag = "10")]
    pub requires_value: Option<bool>,
    #[prost(string, optional, tag = "11")]
    pub old_name: Option<String>,
    #[prost(string, optional, tag = "12")]
    pub deprecation_warning: Option<String>,
    #[prost(string, optional, tag = "13")]
    pub default_value: Option<String>,
    #[prost(string, repeated, tag = "14")]
    pub option_expansions: Vec<String>,
    #[prost(string, optional, tag = "15")]
    pub type_converter: Option<String>,
    #[prost(string, repeated, tag = "16")]
    pub enum_values: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ProtoFlagCollection {
    #[prost(message, repeated, tag = "1")]
    pub flag_infos: Vec<ProtoFlagInfo>,
}

/// OS names fixed by Bazel's `--enable_platform_specific_config` specification.
pub const PLATFORM_CONFIGS: &[&str] = &["linux", "macos", "windows", "freebsd", "openbsd"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazelFlag {
    pub name: String,
    pub has_negative_flag: bool,
    pub documentation: String,
    pub commands: Vec<String>,
    pub abbreviation: Option<String>,
    pub allows_multiple: bool,
    pub effect_tags: Vec<String>,
    pub metadata_tags: Vec<String>,
    pub documentation_category: Option<String>,
    pub requires_value: bool,
    pub old_name: Option<String>,
    pub deprecation_warning: Option<String>,
    pub default_value: Option<String>,
    pub option_expansions: Vec<String>,
    pub type_converter: Option<String>,
    pub enum_values: Vec<String>,
}

impl BazelFlag {
    pub fn is_deprecated(&self) -> bool {
        self.deprecation_warning.is_some()
            || self
                .metadata_tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case("DEPRECATED"))
    }

    pub fn is_hidden(&self) -> bool {
        self.metadata_tags.iter().any(|t| {
            t.eq_ignore_ascii_case("HIDDEN")
                || t.eq_ignore_ascii_case("INTERNAL")
                || t.eq_ignore_ascii_case("UNDOCUMENTED")
        }) || self
            .documentation_category
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("UNDOCUMENTED"))
    }

    pub fn is_incompatible(&self) -> bool {
        self.name.starts_with("incompatible_")
    }

    pub fn is_boolean(&self) -> bool {
        self.has_negative_flag
            || self
                .type_converter
                .as_deref()
                .is_some_and(|tc| tc.eq_ignore_ascii_case("boolean") || tc.contains("Boolean"))
    }

    pub fn is_tristate(&self) -> bool {
        self.type_converter
            .as_deref()
            .is_some_and(|tc| tc.eq_ignore_ascii_case("tristate") || tc.contains("TriState"))
    }

    pub fn is_label_flag(&self) -> bool {
        self.type_converter
            .as_deref()
            .is_some_and(|tc| tc.contains("Label"))
    }
}

impl From<ProtoFlagInfo> for BazelFlag {
    fn from(info: ProtoFlagInfo) -> Self {
        Self {
            name: info.name,
            has_negative_flag: info.has_negative_flag.unwrap_or(false),
            documentation: info.documentation.unwrap_or_default(),
            commands: info.commands,
            abbreviation: info.abbreviation.filter(|s| !s.is_empty()),
            allows_multiple: info.allows_multiple.unwrap_or(false),
            effect_tags: info.effect_tags,
            metadata_tags: info.metadata_tags,
            documentation_category: info.documentation_category.filter(|s| !s.is_empty()),
            requires_value: info.requires_value.unwrap_or(false),
            old_name: info.old_name.filter(|s| !s.is_empty()),
            deprecation_warning: info.deprecation_warning.filter(|s| !s.is_empty()),
            default_value: info.default_value.filter(|s| !s.is_empty()),
            option_expansions: info.option_expansions,
            type_converter: info.type_converter.filter(|s| !s.is_empty()),
            enum_values: info.enum_values,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlagMatch<'a> {
    pub flag: &'a BazelFlag,
    pub negated: bool,
    pub used_old_name: bool,
    pub invalid_negation: bool,
}

#[derive(Clone, Debug, Default)]
pub struct FlagCatalog {
    pub is_loaded: bool,
    flags: Vec<BazelFlag>,
    commands: Vec<String>,
    by_name: HashMap<String, usize>,
    by_old_name: HashMap<String, usize>,
    by_abbrev: HashMap<String, usize>,
}

impl FlagCatalog {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_flags(flags: Vec<BazelFlag>) -> Self {
        let mut by_name = HashMap::with_capacity(flags.len());
        let mut by_old_name = HashMap::new();
        let mut by_abbrev = HashMap::new();
        let mut cmd_set = BTreeSet::new();
        let mut has_non_startup = false;

        for (idx, flag) in flags.iter().enumerate() {
            by_name.entry(flag.name.clone()).or_insert(idx);
            if let Some(old) = &flag.old_name {
                by_old_name.entry(old.clone()).or_insert(idx);
            }
            if let Some(abbrev) = &flag.abbreviation {
                by_abbrev.entry(abbrev.clone()).or_insert(idx);
            }
            for cmd in &flag.commands {
                if cmd != "startup" {
                    has_non_startup = true;
                }
                cmd_set.insert(cmd.clone());
            }
        }

        if has_non_startup {
            cmd_set.insert("common".to_string());
            cmd_set.insert("always".to_string());
        }

        Self {
            is_loaded: !flags.is_empty(),
            flags,
            commands: cmd_set.into_iter().collect(),
            by_name,
            by_old_name,
            by_abbrev,
        }
    }

    pub fn len(&self) -> usize {
        self.flags.len()
    }

    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    pub fn all_flags(&self) -> &[BazelFlag] {
        &self.flags
    }

    pub fn commands(&self) -> &[String] {
        &self.commands
    }

    pub fn is_known_command(&self, command: &str) -> bool {
        if !self.is_loaded {
            return true;
        }
        self.commands.iter().any(|c| c == command)
    }

    pub fn command_allows_config(command: &str) -> bool {
        command != "startup"
    }

    pub fn suggest_similar_command(&self, command: &str) -> Option<&str> {
        if !self.is_loaded {
            return None;
        }
        self.commands
            .iter()
            .filter_map(|cmd| {
                let dist = levenshtein(command, cmd);
                (dist > 0 && dist <= 3).then_some((dist, cmd.as_str()))
            })
            .min_by_key(|(dist, cmd)| (*dist, *cmd))
            .map(|(_, cmd)| cmd)
    }

    pub fn lookup_flag(&self, name: &str) -> Option<FlagMatch<'_>> {
        if let Some(&idx) = self.by_name.get(name) {
            return Some(FlagMatch {
                flag: &self.flags[idx],
                negated: false,
                used_old_name: false,
                invalid_negation: false,
            });
        }
        if let Some(&idx) = self.by_old_name.get(name) {
            return Some(FlagMatch {
                flag: &self.flags[idx],
                negated: false,
                used_old_name: true,
                invalid_negation: false,
            });
        }
        if let Some(stripped) = name.strip_prefix("no")
            && !stripped.is_empty()
        {
            if let Some(&idx) = self.by_name.get(stripped) {
                let flag = &self.flags[idx];
                return Some(FlagMatch {
                    flag,
                    negated: true,
                    used_old_name: false,
                    invalid_negation: !flag.has_negative_flag,
                });
            }
            if let Some(&idx) = self.by_old_name.get(stripped) {
                let flag = &self.flags[idx];
                return Some(FlagMatch {
                    flag,
                    negated: true,
                    used_old_name: true,
                    invalid_negation: !flag.has_negative_flag,
                });
            }
        }
        None
    }

    pub fn lookup_abbrev(&self, abbrev: &str) -> Option<&BazelFlag> {
        self.by_abbrev.get(abbrev).map(|&idx| &self.flags[idx])
    }

    pub fn is_valid_for_command(flag: &BazelFlag, command: &str) -> bool {
        if command == "startup" {
            return flag.commands.iter().any(|c| c == "startup");
        }
        if command == "common" || command == "always" {
            return flag.commands.iter().any(|c| c != "startup");
        }
        flag.commands
            .iter()
            .any(|c| c == command || c == "common" || c == "always")
    }

    pub fn flags_for_command<'a>(&'a self, command: &str) -> impl Iterator<Item = &'a BazelFlag> {
        let command = command.to_string();
        self.flags
            .iter()
            .filter(move |flag| Self::is_valid_for_command(flag, &command))
    }

    pub fn incompatible_flags(&self) -> impl Iterator<Item = &BazelFlag> {
        self.flags.iter().filter(|flag| flag.is_incompatible())
    }

    pub fn suggest_similar_flags(&self, name: &str, command: &str, max: usize) -> Vec<&BazelFlag> {
        let base = name.strip_prefix("no").unwrap_or(name);
        let mut candidates: Vec<(usize, &BazelFlag)> = self
            .flags_for_command(command)
            .filter(|flag| !flag.is_hidden())
            .filter_map(|flag| {
                let dist = levenshtein(base, &flag.name).min(levenshtein(name, &flag.name));
                (dist > 0 && dist <= 3).then_some((dist, flag))
            })
            .collect();
        candidates.sort_by_key(|(dist, flag)| (*dist, flag.name.as_str()));
        candidates
            .into_iter()
            .take(max)
            .map(|(_, flag)| flag)
            .collect()
    }
}

pub fn decode_flags_as_proto(output: &[u8]) -> anyhow::Result<FlagCatalog> {
    let raw = decode_base64(output)?;
    let collection = ProtoFlagCollection::decode(raw.as_slice())?;
    let flags: Vec<BazelFlag> = collection
        .flag_infos
        .into_iter()
        .filter(|f| !f.name.is_empty())
        .map(BazelFlag::from)
        .collect();
    if flags.is_empty() {
        bail!("decoded FlagCollection contained no flags");
    }
    Ok(FlagCatalog::from_flags(flags))
}

fn decode_base64(input: &[u8]) -> anyhow::Result<Vec<u8>> {
    fn val(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let cleaned: Vec<u8> = input
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        bail!("empty base64 input");
    }
    if !cleaned.len().is_multiple_of(4) {
        bail!("invalid base64 length: {}", cleaned.len());
    }

    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for chunk in cleaned.as_chunks::<4>().0 {
        let a = val(chunk[0]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
        let b = val(chunk[1]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
        out.push((a << 2) | (b >> 4));

        if chunk[2] != b'=' {
            let c = val(chunk[2]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
            out.push(((b & 0x0f) << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
                out.push(((c & 0x03) << 6) | d);
            }
        } else if chunk[3] != b'=' {
            bail!("invalid base64 padding");
        }
    }
    Ok(out)
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0; b_chars.len() + 1];

    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[b_chars.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_base64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn empty_catalog_defers_command_checks() {
        let catalog = FlagCatalog::empty();
        assert!(!catalog.is_loaded);
        assert!(catalog.is_empty());
        assert!(catalog.commands().is_empty());
        assert!(catalog.is_known_command("build"));
        assert!(catalog.is_known_command("anything"));
        assert!(catalog.suggest_similar_command("buid").is_none());
        assert!(!FlagCatalog::command_allows_config("startup"));
        assert!(FlagCatalog::command_allows_config("build"));
    }

    #[test]
    fn roundtrip_flags_as_proto_and_dynamic_commands() {
        let collection = ProtoFlagCollection {
            flag_infos: vec![
                ProtoFlagInfo {
                    name: "keep_going".to_string(),
                    has_negative_flag: Some(true),
                    documentation: Some("Keep going on error.".to_string()),
                    commands: vec!["build".to_string(), "test".to_string()],
                    abbreviation: Some("k".to_string()),
                    allows_multiple: Some(false),
                    requires_value: Some(false),
                    default_value: Some("false".to_string()),
                    old_name: Some("old_keep_going".to_string()),
                    ..Default::default()
                },
                ProtoFlagInfo {
                    name: "test_output".to_string(),
                    has_negative_flag: Some(false),
                    commands: vec!["test".to_string()],
                    requires_value: Some(true),
                    enum_values: vec!["summary".to_string(), "errors".to_string()],
                    ..Default::default()
                },
                ProtoFlagInfo {
                    name: "output_base".to_string(),
                    commands: vec!["startup".to_string()],
                    requires_value: Some(true),
                    ..Default::default()
                },
                ProtoFlagInfo {
                    name: "internal_debug".to_string(),
                    commands: vec!["build".to_string()],
                    metadata_tags: vec!["HIDDEN".to_string()],
                    ..Default::default()
                },
            ],
        };
        let encoded = encode_base64(&collection.encode_to_vec());
        let catalog = decode_flags_as_proto(encoded.as_bytes()).unwrap();
        assert!(catalog.is_loaded);
        assert_eq!(catalog.len(), 4);
        assert_eq!(
            catalog.commands(),
            &["always", "build", "common", "startup", "test"]
        );
        assert!(catalog.is_known_command("build"));
        assert!(!catalog.is_known_command("buid"));
        assert_eq!(catalog.suggest_similar_command("buid"), Some("build"));

        let m = catalog.lookup_flag("nokeep_going").unwrap();
        assert!(m.negated);
        assert!(!m.invalid_negation);
        assert_eq!(m.flag.name, "keep_going");

        let old = catalog.lookup_flag("old_keep_going").unwrap();
        assert!(old.used_old_name);
        assert_eq!(old.flag.name, "keep_going");

        let bad_neg = catalog.lookup_flag("notest_output").unwrap();
        assert!(bad_neg.invalid_negation);

        assert_eq!(catalog.lookup_abbrev("k").unwrap().name, "keep_going");
        assert!(FlagCatalog::is_valid_for_command(
            catalog.lookup_flag("output_base").unwrap().flag,
            "startup"
        ));
        assert!(!FlagCatalog::is_valid_for_command(
            catalog.lookup_flag("output_base").unwrap().flag,
            "build"
        ));
        assert!(FlagCatalog::is_valid_for_command(
            catalog.lookup_flag("keep_going").unwrap().flag,
            "common"
        ));
        assert!(
            catalog
                .lookup_flag("internal_debug")
                .unwrap()
                .flag
                .is_hidden()
        );
        assert_eq!(
            catalog.suggest_similar_flags("test_outpt", "test", 3)[0].name,
            "test_output"
        );
    }
}
