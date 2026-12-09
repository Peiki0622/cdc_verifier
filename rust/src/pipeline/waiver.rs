//! External YAML waiver file loader, glob matcher, and template generator.
//!
//! Waivers are strictly honored in `engineer` profile and forcibly ignored in `benchmark` profile.

use crate::model::{Finding, SuppressedFinding};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WaiverError {
    #[error("failed to read waiver file `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse waiver YAML `{path}`: {source}")]
    Yaml {
        path: String,
        #[source]
        source: serde_yaml_ng::Error,
    },
    #[error("invalid waiver entry #{index}: {message}")]
    Validation { index: usize, message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaiverEntry {
    pub rule_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sink: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaiverFile {
    #[serde(default)]
    pub waivers: Vec<WaiverEntry>,
}

struct CompiledWaiver {
    entry: WaiverEntry,
    rule_matcher: GlobMatcher,
    src_dom_matcher: Option<GlobMatcher>,
    dst_dom_matcher: Option<GlobMatcher>,
    source_matcher: Option<GlobMatcher>,
    sink_matcher: Option<GlobMatcher>,
}

pub struct WaiverEngine {
    compiled: Vec<CompiledWaiver>,
}

impl WaiverEngine {
    pub fn load(path: &Path) -> Result<Self, WaiverError> {
        let raw = fs::read_to_string(path).map_err(|source| WaiverError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let wf: WaiverFile = serde_yaml_ng::from_str(&raw).map_err(|source| WaiverError::Yaml {
            path: path.display().to_string(),
            source,
        })?;
        Self::compile(wf)
    }

    pub fn compile(wf: WaiverFile) -> Result<Self, WaiverError> {
        let mut compiled = Vec::with_capacity(wf.waivers.len());
        for (idx, entry) in wf.waivers.into_iter().enumerate() {
            if entry.rule_id.trim().is_empty() {
                return Err(WaiverError::Validation {
                    index: idx + 1,
                    message: "`rule_id` must be non-empty".into(),
                });
            }
            if entry.reason.trim().is_empty() {
                return Err(WaiverError::Validation {
                    index: idx + 1,
                    message: "`reason` is required for auditability".into(),
                });
            }
            let compile_glob = |pat: &str| -> Result<GlobMatcher, WaiverError> {
                GlobBuilder::new(pat)
                    .backslash_escape(true)
                    .build()
                    .map(|g| g.compile_matcher())
                    .map_err(|e| WaiverError::Validation {
                        index: idx + 1,
                        message: format!("invalid glob `{pat}`: {e}"),
                    })
            };
            let rule_matcher = compile_glob(&entry.rule_id)?;
            let src_dom_matcher = entry.src_domain.as_deref().map(compile_glob).transpose()?;
            let dst_dom_matcher = entry.dst_domain.as_deref().map(compile_glob).transpose()?;
            let source_matcher = entry.source.as_deref().map(compile_glob).transpose()?;
            let sink_matcher = entry.sink.as_deref().map(compile_glob).transpose()?;

            compiled.push(CompiledWaiver {
                entry,
                rule_matcher,
                src_dom_matcher,
                dst_dom_matcher,
                source_matcher,
                sink_matcher,
            });
        }
        Ok(Self { compiled })
    }

    /// Partition findings into `(active, suppressed)`.
    pub fn apply(&self, findings: Vec<Finding>) -> (Vec<Finding>, Vec<SuppressedFinding>) {
        let mut active = Vec::new();
        let mut suppressed = Vec::new();
        for f in findings {
            if let Some(matched) = self.match_finding(&f) {
                suppressed.push(SuppressedFinding {
                    finding: f,
                    reason: matched.entry.reason.clone(),
                    source: "waiver".to_string(),
                    owner: matched.entry.owner.clone(),
                });
            } else {
                active.push(f);
            }
        }
        (active, suppressed)
    }

    fn match_finding(&self, f: &Finding) -> Option<&CompiledWaiver> {
        for cw in &self.compiled {
            if !cw.rule_matcher.is_match(&f.code) {
                continue;
            }
            if let Some(ref m) = cw.src_dom_matcher {
                if !m.is_match(f.src_domain.as_deref().unwrap_or("")) {
                    continue;
                }
            }
            if let Some(ref m) = cw.dst_dom_matcher {
                if !m.is_match(f.dst_domain.as_deref().unwrap_or("")) {
                    continue;
                }
            }
            if let Some(ref m) = cw.source_matcher {
                if !m.is_match(f.source.as_deref().unwrap_or("")) {
                    continue;
                }
            }
            if let Some(ref m) = cw.sink_matcher {
                if !m.is_match(&f.sink) {
                    continue;
                }
            }
            return Some(cw);
        }
        None
    }
}

fn escape_glob_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '{' | '}') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Generate a ready-to-edit YAML waiver template for all active findings.
pub fn generate_waiver_template(findings: &[Finding]) -> String {
    let entries: Vec<WaiverEntry> = findings
        .iter()
        .map(|f| WaiverEntry {
            rule_id: escape_glob_literal(&f.code),
            src_domain: f.src_domain.as_deref().map(escape_glob_literal),
            dst_domain: f.dst_domain.as_deref().map(escape_glob_literal),
            source: f.source.as_deref().map(escape_glob_literal),
            sink: Some(escape_glob_literal(&f.sink)),
            reason: "TODO: justify why this crossing is safe".to_string(),
            owner: Some("TODO: owner@team".to_string()),
        })
        .collect();
    let wf = WaiverFile { waivers: entries };
    serde_yaml_ng::to_string(&wf).unwrap_or_else(|_| "waivers: []\n".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Severity;

    #[test]
    fn generated_waiver_template_escapes_indexed_signal_names() {
        let target = Finding::structural(
            Severity::Error,
            "CDC-001",
            Some("clk[0]".into()),
            Some("clk[1]".into()),
            Some(r"\gen[0].src_q[0]".into()),
            "q[0]",
            "crossing",
            None,
        );
        let lookalike_q0 = Finding {
            sink: "q0".into(),
            ..target.clone()
        };
        let neighbor_q1 = Finding {
            sink: "q[1]".into(),
            ..target.clone()
        };

        let yaml = generate_waiver_template(std::slice::from_ref(&target));
        let parsed: WaiverFile = serde_yaml_ng::from_str(&yaml).expect("valid waiver YAML");
        let engine = WaiverEngine::compile(parsed).expect("compile generated waiver");

        let (active, suppressed) = engine.apply(vec![
            target.clone(),
            lookalike_q0.clone(),
            neighbor_q1.clone(),
        ]);
        assert_eq!(suppressed.len(), 1);
        assert_eq!(suppressed[0].finding.sink, "q[0]");
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].sink, "q0");
        assert_eq!(active[1].sink, "q[1]");
    }

    #[test]
    fn rejects_unknown_waiver_selector_fields() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let p = tmp.path().join("typo_waivers.yaml");
        for bad_yaml in [
            "waivers:\n  - rule_id: CDC-001\n    snik: dst_q\n    reason: typo\n",
            "waivers: []\nextra_top_key: true\n",
        ] {
            fs::write(&p, bad_yaml).unwrap();
            assert!(matches!(
                WaiverEngine::load(&p),
                Err(WaiverError::Yaml { .. })
            ));
        }
    }
}
