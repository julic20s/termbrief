use crate::config::RedactionConfig;
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{Captures, Regex};
use std::collections::HashMap;
use std::net::Ipv4Addr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPolicy {
    /// Normal capture and redaction.
    Allow,
    /// Skip recording this command completely (e.g. leading space or ignored directory).
    SkipSessionEvent,
    /// Record that a sensitive command ran, but omit its raw arguments and stdout/stderr.
    OmitOutput,
}

struct CompiledRule {
    name: String,
    regex: Regex,
}

struct GroupRule {
    name: String,
    regex: Regex,
    /// Capture group index of prefix (kept intact) and secret (masked), plus optional suffix.
    has_suffix: bool,
}

/// Session-scoped in-memory pseudonymizer (never persisted to disk).
#[derive(Debug, Default, Clone)]
pub struct SessionVault {
    consistent: bool,
    seen: HashMap<(String, String), String>,
    counters: HashMap<String, usize>,
}

impl SessionVault {
    pub fn new(consistent: bool) -> Self {
        Self {
            consistent,
            seen: HashMap::new(),
            counters: HashMap::new(),
        }
    }

    pub fn set_consistent(&mut self, consistent: bool) {
        self.consistent = consistent;
    }

    pub fn token_for(&mut self, category: &str, raw_value: &str) -> String {
        let cat = category
            .trim_matches(|c| c == '<' || c == '>')
            .to_uppercase();
        if !self.consistent {
            return format!("<{}>", cat);
        }
        let key = (cat.clone(), raw_value.to_string());
        if let Some(existing) = self.seen.get(&key) {
            return existing.clone();
        }
        let next = {
            let entry = self.counters.entry(cat.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        let placeholder = format!("<{}_{}>", cat, next);
        self.seen.insert(key, placeholder.clone());
        placeholder
    }
}

pub struct RedactorEngine {
    cfg: RedactionConfig,
    home_dir: Option<String>,
    ignored_cmd_globs: GlobSet,
    ignored_dirs: Vec<String>,
    allow_regexes: Vec<Regex>,
    custom_rules: Vec<CompiledRule>,
    env_ac: Option<AhoCorasick>,
    api_key_rules: Vec<CompiledRule>,
    cli_group_rules: Vec<GroupRule>,
    ip_regex: Regex,
    email_regex: Regex,
    entropy_candidate_regex: Regex,
    placeholder_guard_regex: Regex,
}

impl RedactorEngine {
    pub fn new(cfg: RedactionConfig) -> Result<Self> {
        let home_dir = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());

        // Compile ignored_commands GlobSet
        let mut cmd_builder = GlobSetBuilder::new();
        for pat in &cfg.ignored_commands {
            let glob = GlobBuilder::new(pat)
                .case_insensitive(true)
                .build()
                .with_context(|| format!("Invalid glob in redaction.ignored_commands: {}", pat))?;
            cmd_builder.add(glob);
        }
        let ignored_cmd_globs = cmd_builder.build()?;

        // Expand ~ in ignored_dirs
        let ignored_dirs = cfg
            .ignored_dirs
            .iter()
            .map(|d| expand_tilde(d, home_dir.as_deref()))
            .collect();

        // Compile allowlist regexes
        let mut allow_regexes = Vec::new();
        for pat in &cfg.allow_patterns {
            let re = Regex::new(pat)
                .with_context(|| format!("Invalid regex in redaction.allow_patterns: {}", pat))?;
            allow_regexes.push(re);
        }

        // Compile custom rules
        let mut custom_rules = Vec::new();
        for rule in &cfg.custom_rules {
            let re = Regex::new(&rule.pattern).with_context(|| {
                format!(
                    "Invalid regex in redaction.custom_rules '{}': {}",
                    rule.name, rule.pattern
                )
            })?;
            let label = rule
                .placeholder
                .clone()
                .unwrap_or_else(|| rule.name.clone());
            custom_rules.push(CompiledRule {
                name: label,
                regex: re,
            });
        }

        // Build in-memory sensitive environment variable Aho-Corasick matcher
        let env_ac = if cfg.redact_env_values {
            Self::build_env_automaton(&cfg)?
        } else {
            None
        };

        // Built-in API key & cryptographic secret patterns
        let api_key_rules = if cfg.redact_api_keys {
            vec![
                CompiledRule {
                    name: "PRIVATE_KEY".into(),
                    regex: Regex::new(
                        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                    )?,
                },
                CompiledRule {
                    name: "OPENAI_KEY".into(),
                    regex: Regex::new(r"\bsk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{16,}\b")?,
                },
                CompiledRule {
                    name: "GOOGLE_KEY".into(),
                    regex: Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b")?,
                },
                CompiledRule {
                    name: "AWS_KEY".into(),
                    regex: Regex::new(r"\b(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}\b")?,
                },
                CompiledRule {
                    name: "GITHUB_TOKEN".into(),
                    regex: Regex::new(
                        r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{24,}|github_pat_[A-Za-z0-9_]{24,})\b",
                    )?,
                },
                CompiledRule {
                    name: "API_TOKEN".into(),
                    regex: Regex::new(
                        r"\b(?:glpat-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|hf_[A-Za-z0-9]{20,}|npm_[A-Za-z0-9]{20,}|pypi-[A-Za-z0-9_-]{24,})\b",
                    )?,
                },
                CompiledRule {
                    name: "JWT".into(),
                    regex: Regex::new(
                        r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b",
                    )?,
                },
            ]
        } else {
            Vec::new()
        };

        // Built-in CLI flag, URL credential, HTTP header & KV secret rules
        let cli_group_rules = if cfg.redact_cli_secrets {
            vec![
                GroupRule {
                    name: "URL_SECRET".into(),
                    regex: Regex::new(
                        r"((?:postgres|postgresql|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp|amqps|http|https)://[^:/@\s'&quot;]+:)([^@\s'&quot;]+)(@)"
                            .replace("&quot;", "\"")
                            .as_str(),
                    )?,
                    has_suffix: true,
                },
                GroupRule {
                    name: "AUTH_TOKEN".into(),
                    regex: Regex::new(
                        r#"(?i)(authorization\s*[:=]\s*['"]?(?:bearer|basic|token)\s+)([A-Za-z0-9._~+/=-]{6,})"#,
                    )?,
                    has_suffix: false,
                },
                GroupRule {
                    name: "HEADER_SECRET".into(),
                    regex: Regex::new(
                        r#"(?i)((?:x-api-key|x-auth-token|api-key)\s*[:=]\s*['"]?)([^\s'"]{6,})"#,
                    )?,
                    has_suffix: false,
                },
                GroupRule {
                    name: "CLI_SECRET".into(),
                    regex: Regex::new(
                        r#"(?i)((?:--(?:password|passwd|secret|token|api-key|apikey|access-key|client-secret|private-key|auth-token))(?:\s*=\s*|\s+)['"]?)([^\s'"]+)"#,
                    )?,
                    has_suffix: false,
                },
                GroupRule {
                    name: "CLI_USER_PASS".into(),
                    regex: Regex::new(r#"(-u\s+['"]?[A-Za-z0-9._-]+:)([^\s'"]+)"#)?,
                    has_suffix: false,
                },
                GroupRule {
                    name: "ENV_SECRET".into(),
                    regex: Regex::new(
                        r#"(?i)\b([A-Z0-9_]*(?:PASSWORD|PASSWD|SECRET|API_KEY|APIKEY|ACCESS_KEY|PRIVATE_KEY|AUTH_TOKEN|CLIENT_SECRET|BEARER_TOKEN|TOKEN)[A-Z0-9_]*\s*[:=]\s*['"]?)([^\s'";#,}]+)"#,
                    )?,
                    has_suffix: false,
                },
            ]
        } else {
            Vec::new()
        };

        let ip_regex =
            Regex::new(r"\b(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}\b")?;
        let email_regex = Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b")?;
        let min_len = cfg.entropy_min_len.max(12);
        let entropy_candidate_regex = Regex::new(&format!(r"[A-Za-z0-9+/=_-]{{{},}}", min_len))?;
        let placeholder_guard_regex = Regex::new(r"<[A-Z0-9_]+>")?;

        Ok(Self {
            cfg,
            home_dir,
            ignored_cmd_globs,
            ignored_dirs,
            allow_regexes,
            custom_rules,
            env_ac,
            api_key_rules,
            cli_group_rules,
            ip_regex,
            email_regex,
            entropy_candidate_regex,
            placeholder_guard_regex,
        })
    }

    fn build_env_automaton(cfg: &RedactionConfig) -> Result<Option<AhoCorasick>> {
        let mut env_glob_builder = GlobSetBuilder::new();
        for pat in &cfg.sensitive_env_patterns {
            let glob = GlobBuilder::new(pat)
                .case_insensitive(true)
                .build()
                .with_context(|| {
                    format!("Invalid glob in redaction.sensitive_env_patterns: {}", pat)
                })?;
            env_glob_builder.add(glob);
        }
        let env_globs = env_glob_builder.build()?;

        let mut secrets = Vec::new();
        for (k, v) in std::env::vars() {
            let k_upper = k.to_ascii_uppercase();
            if matches!(
                k_upper.as_str(),
                "PATH"
                    | "HOME"
                    | "USER"
                    | "LOGNAME"
                    | "SHELL"
                    | "TERM"
                    | "PWD"
                    | "OLDPWD"
                    | "SSH_AUTH_SOCK"
                    | "XDG_SESSION_TYPE"
                    | "DBUS_SESSION_BUS_ADDRESS"
            ) {
                continue;
            }
            if !env_globs.is_match(&k) {
                continue;
            }
            let trimmed = v.trim();
            if trimmed.chars().count() < cfg.env_value_min_len {
                continue;
            }
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "true" | "false" | "localhost" | "127.0.0.1" | "none" | "null"
            ) {
                continue;
            }
            secrets.push(trimmed.to_string());
        }

        secrets.sort_by_key(|b| std::cmp::Reverse(b.len()));
        secrets.dedup();

        if secrets.is_empty() {
            return Ok(None);
        }

        let ac = AhoCorasickBuilder::new()
            .match_kind(MatchKind::LeftmostLongest)
            .build(&secrets)
            .context("Failed to compile sensitive env automaton")?;
        Ok(Some(ac))
    }

    pub fn new_vault(&self) -> SessionVault {
        SessionVault::new(self.cfg.consistent_placeholders)
    }

    pub fn evaluate_command(&self, raw_cmd: &str, cwd: &str) -> CommandPolicy {
        if !self.cfg.enabled {
            return CommandPolicy::Allow;
        }
        if self.cfg.ignore_leading_space && (raw_cmd.starts_with(' ') || raw_cmd.starts_with('\t'))
        {
            return CommandPolicy::SkipSessionEvent;
        }
        let normalized_cwd = expand_tilde(cwd, self.home_dir.as_deref());
        for dir in &self.ignored_dirs {
            if !dir.is_empty()
                && (normalized_cwd == *dir
                    || normalized_cwd.starts_with(&format!("{}/", dir.trim_end_matches('/'))))
            {
                return CommandPolicy::SkipSessionEvent;
            }
        }
        let trimmed = raw_cmd.trim();
        if self.ignored_cmd_globs.is_match(trimmed) {
            return CommandPolicy::OmitOutput;
        }
        CommandPolicy::Allow
    }

    pub fn redact(&self, input: &str, vault: &mut SessionVault) -> String {
        if !self.cfg.enabled || input.is_empty() {
            return input.to_string();
        }

        // Protect allowlist matches with temporary sentinels
        let mut allow_saved: Vec<String> = Vec::new();
        let mut text = input.to_string();
        for re in &self.allow_regexes {
            text = re
                .replace_all(&text, |caps: &Captures<'_>| {
                    let idx = allow_saved.len();
                    allow_saved.push(caps[0].to_string());
                    format!("\x00TBALLOW{}\x00", idx)
                })
                .into_owned();
        }

        // Stage 1: Custom user rules
        for rule in &self.custom_rules {
            text = rule
                .regex
                .replace_all(&text, |caps: &Captures<'_>| {
                    vault.token_for(&rule.name, &caps[0])
                })
                .into_owned();
        }

        // Stage 2: Exact sensitive env variable values in RAM
        if let Some(ac) = &self.env_ac {
            let mut out = String::with_capacity(text.len());
            let mut last = 0;
            for mat in ac.find_iter(&text) {
                out.push_str(&text[last..mat.start()]);
                let matched = &text[mat.start()..mat.end()];
                out.push_str(&vault.token_for("ENV_VAL", matched));
                last = mat.end();
            }
            out.push_str(&text[last..]);
            text = out;
        }

        // Stage 3: Known API keys, PEM private keys, JWTs
        for rule in &self.api_key_rules {
            text = rule
                .regex
                .replace_all(&text, |caps: &Captures<'_>| {
                    vault.token_for(&rule.name, &caps[0])
                })
                .into_owned();
        }

        // Stage 4: Contextual CLI flags, headers, URLs & KV pairs
        for rule in &self.cli_group_rules {
            text = rule
                .regex
                .replace_all(&text, |caps: &Captures<'_>| {
                    let prefix = &caps[1];
                    let secret = &caps[2];
                    if self.placeholder_guard_regex.is_match(secret) {
                        return caps[0].to_string();
                    }
                    let masked = vault.token_for(&rule.name, secret);
                    if rule.has_suffix {
                        format!("{}{}{}", prefix, masked, &caps[3])
                    } else {
                        format!("{}{}", prefix, masked)
                    }
                })
                .into_owned();
        }

        // Stage 5: IPv4, Emails, Home path
        if self.cfg.redact_ips {
            text = self
                .ip_regex
                .replace_all(&text, |caps: &Captures<'_>| {
                    let ip_str = &caps[0];
                    if ip_str == "127.0.0.1" || ip_str == "0.0.0.0" {
                        return ip_str.to_string();
                    }
                    if self.cfg.redact_private_ips_only {
                        if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
                            if !ip.is_private() {
                                return ip_str.to_string();
                            }
                        }
                    }
                    vault.token_for("IP", ip_str)
                })
                .into_owned();
        }

        if self.cfg.redact_emails {
            text = self
                .email_regex
                .replace_all(&text, |caps: &Captures<'_>| {
                    vault.token_for("EMAIL", &caps[0])
                })
                .into_owned();
        }

        if self.cfg.redact_home_dir {
            if let Some(home) = &self.home_dir {
                if !home.is_empty() && home != "/" {
                    text = text.replace(home, "~");
                }
            }
        }

        // Stage 6: High Shannon Entropy unknown tokens
        if self.cfg.redact_high_entropy {
            text = self.redact_entropy_tokens(&text, vault);
        }

        // Restore allowlist sentinels
        for (idx, original) in allow_saved.into_iter().enumerate() {
            let sentinel = format!("\x00TBALLOW{}\x00", idx);
            text = text.replace(&sentinel, &original);
        }

        text
    }

    fn redact_entropy_tokens(&self, text: &str, vault: &mut SessionVault) -> String {
        let bytes = text.as_bytes();
        self.entropy_candidate_regex
            .replace_all(text, |caps: &Captures<'_>| {
                let Some(m) = caps.get(0) else {
                    return String::new();
                };
                let token = m.as_str();

                // Skip tokens adjacent to path slashes or placeholders `<...>`
                if m.start() > 0 && matches!(bytes[m.start() - 1], b'/' | b'<' | b'\x00') {
                    return token.to_string();
                }
                if m.end() < bytes.len() && matches!(bytes[m.end()], b'/' | b'>' | b'\x00') {
                    return token.to_string();
                }

                if !looks_like_high_entropy_secret(token, self.cfg.entropy_threshold) {
                    return token.to_string();
                }

                vault.token_for("HIGH_ENTROPY", token)
            })
            .into_owned()
    }
}

fn expand_tilde(path: &str, home: Option<&str>) -> String {
    if let Some(h) = home {
        if path == "~" {
            return h.to_string();
        }
        if let Some(rest) = path.strip_prefix("~/") {
            return format!("{}/{}", h.trim_end_matches('/'), rest);
        }
    }
    path.to_string()
}

pub fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut counts: HashMap<char, usize> = HashMap::new();
    let mut total = 0usize;
    for ch in s.chars() {
        *counts.entry(ch).or_insert(0) += 1;
        total += 1;
    }
    let len = total as f64;
    counts.values().fold(0.0, |acc, &c| {
        let p = (c as f64) / len;
        acc - p * p.log2()
    })
}

fn looks_like_high_entropy_secret(token: &str, threshold: f64) -> bool {
    // Ignore snake_case or kebab-case identifier names without mixed digits+case
    let has_upper = token.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = token.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = token.chars().any(|c| c.is_ascii_digit());

    // Pure letters (like long class names or words) are almost never random keys
    if !has_digit {
        return false;
    }

    // Standard 40-char lowercase hex git commit SHA: avoid noisy false positives on `git log`
    if token.len() == 40 && token.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return false;
    }

    // Require at least 2 character classes with digits (e.g. upper+lower+digit, or hex >= 32 chars)
    let is_long_hex =
        token.len() >= 32 && token.chars().all(|c| c.is_ascii_hexdigit()) && token.len() != 40;
    if !(has_upper && has_lower && has_digit) && !is_long_hex {
        return false;
    }

    shannon_entropy(token) >= threshold
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CustomRedactionRule;

    #[test]
    fn test_builtin_and_consistent_redaction() {
        let mut cfg = RedactionConfig {
            redact_ips: true,
            ..RedactionConfig::default()
        };
        cfg.custom_rules.push(CustomRedactionRule {
            name: "CORP_ID".into(),
            pattern: r"EMP-\d{6}".into(),
            placeholder: Some("EMP_ID".into()),
        });
        cfg.allow_patterns.push(r"SAFE_TOKEN_[A-Za-z0-9]+".into());

        let engine = RedactorEngine::new(cfg).unwrap();
        let mut vault = engine.new_vault();

        let raw = "curl -H 'Authorization: Bearer sk-proj-1234567890abcdefghijkl' \
                   postgres://admin:s3cr3tP@ss!@10.24.1.8:5432/db \
                   --password 'mySuperSecretPassword123' \
                   ping 10.24.1.8 and 10.24.1.9 for EMP-884210 with SAFE_TOKEN_Abc123Xyz9876543210";

        let out = engine.redact(raw, &mut vault);
        assert!(!out.contains("sk-proj-1234567890abcdefghijkl"));
        assert!(!out.contains("s3cr3tP@ss!"));
        assert!(!out.contains("mySuperSecretPassword123"));
        assert!(!out.contains("10.24.1.8"));
        assert!(!out.contains("EMP-884210"));
        assert!(out.contains("SAFE_TOKEN_Abc123Xyz9876543210"));
        // 10.24.1.8 appears twice and maps consistently to <IP_1>, while 10.24.1.9 maps to <IP_2>
        assert_eq!(out.matches("<IP_1>").count(), 2);
        assert!(out.contains("<IP_2>"));
        assert!(out.contains("<EMP_ID_1>"));
    }

    #[test]
    fn test_mkdir_p_not_false_positive() {
        let engine = RedactorEngine::new(RedactionConfig::default()).unwrap();
        let mut vault = engine.new_vault();
        let cmd = "mkdir -p src/redactor && docker run -p 8080:80 nginx";
        let out = engine.redact(cmd, &mut vault);
        assert_eq!(out, cmd);
    }

    #[test]
    fn test_command_policies() {
        let engine = RedactorEngine::new(RedactionConfig::default()).unwrap();
        assert_eq!(
            engine.evaluate_command(" mysql -uroot -p123", "/tmp"),
            CommandPolicy::SkipSessionEvent
        );
        assert_eq!(
            engine.evaluate_command("cat .env.production", "/tmp"),
            CommandPolicy::OmitOutput
        );
        assert_eq!(
            engine.evaluate_command("cargo test", "/tmp"),
            CommandPolicy::Allow
        );
    }
}
