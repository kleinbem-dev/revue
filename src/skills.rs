use crate::config::SkillRule;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub triggers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedSkill {
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub triggers: Vec<String>,
}

/// Discover the primary skills directory on this host via config, env, local path, or XDG/agent dirs.
pub fn find_skills_dir(configured_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = configured_path
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        if path.is_dir() {
            return Some(path);
        }
    }

    if let Ok(env_path) = std::env::var("REVUE_SKILLS_DIR")
        && !env_path.trim().is_empty()
    {
        let path = PathBuf::from(env_path);
        if path.is_dir() {
            return Some(path);
        }
    }

    let local_skills = PathBuf::from("./skills");
    if local_skills.is_dir() {
        return Some(local_skills);
    }

    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        let xdg_skills = PathBuf::from(xdg).join("revue/skills");
        if xdg_skills.is_dir() {
            return Some(xdg_skills);
        }
    }

    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let home_path = PathBuf::from(home);
        for rel in [
            ".config/revue/skills",
            ".gemini/config/skills",
            ".agents/skills",
        ] {
            let candidate = home_path.join(rel);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Load a single skill from a directory containing a SKILL.md file
pub fn load_skill_from_dir(dir: &Path) -> Option<LoadedSkill> {
    let skill_file = dir.join("SKILL.md");
    if !skill_file.is_file() {
        return None;
    }

    let content = match std::fs::read_to_string(&skill_file) {
        Ok(c) => c,
        Err(_) => return None,
    };

    let dir_name = dir.file_name()?.to_string_lossy().to_string();
    let (name, description, body) = parse_frontmatter(&content, &dir_name);
    let triggers = default_triggers_for_skill(&name);

    // Limit body to top 150 lines so context window remains fast and crisp
    let trimmed_body: String = body.lines().take(150).collect::<Vec<_>>().join("\n");

    Some(LoadedSkill {
        name,
        description,
        instructions: trimmed_body,
        triggers,
    })
}

/// Parse YAML frontmatter (between `---` markers)
fn parse_frontmatter(content: &str, fallback_name: &str) -> (String, String, String) {
    let mut lines = content.lines();
    if lines.next() != Some("---") {
        return (
            fallback_name.to_string(),
            String::new(),
            content.to_string(),
        );
    }

    let mut name = fallback_name.to_string();
    let mut description = String::new();
    let mut in_frontmatter = true;
    let mut body_lines = Vec::new();

    for line in lines {
        if in_frontmatter {
            if line == "---" {
                in_frontmatter = false;
                continue;
            }
            if let Some(val) = line.strip_prefix("name:") {
                name = val.trim().to_string();
            } else if let Some(val) = line.strip_prefix("description:") {
                description = val.trim().to_string();
            }
        } else {
            body_lines.push(line);
        }
    }

    (name, description, body_lines.join("\n"))
}

/// Match patterns / extensions associated with known fleet skills
fn default_triggers_for_skill(skill_name: &str) -> Vec<String> {
    match skill_name {
        "svelte-core-bestpractices" | "svelte-code-writer" => vec![
            ".svelte".to_string(),
            ".svelte.ts".to_string(),
            ".svelte.js".to_string(),
        ],
        "kleinbem-fleet" => vec![
            ".nix".to_string(),
            "flake.lock".to_string(),
            "justfile".to_string(),
            "hosts/".to_string(),
            "modules/".to_string(),
        ],
        "home-assistant-best-practices" => vec![
            "hass".to_string(),
            "home-assistant".to_string(),
            "automations.yaml".to_string(),
            "scripts.yaml".to_string(),
        ],
        "jj-workflow" => vec![".jj".to_string(), "workspaces".to_string()],
        "agent-ops" => vec!["justfile".to_string(), ".github/workflows/".to_string()],
        "nixpkgs-packaging" | "nixos-org" | "nixpkgs-contributing" => vec![
            "pkgs/".to_string(),
            "package.nix".to_string(),
            "default.nix".to_string(),
        ],
        "mesh-llm-contributing" => {
            vec!["mesh".to_string(), "cuda".to_string(), "llama".to_string()]
        }
        _ => vec![skill_name.to_string()],
    }
}

/// Check if a skill should be activated for the given modified files
pub fn is_skill_triggered(skill: &LoadedSkill, changed_files: &[String]) -> bool {
    for trigger in &skill.triggers {
        for file in changed_files {
            let lower_file = file.to_lowercase();
            let lower_trigger = trigger.to_lowercase();

            if lower_trigger.starts_with('.') && lower_file.ends_with(&lower_trigger) {
                return true;
            }
            if lower_file.contains(&lower_trigger) {
                return true;
            }
        }
    }
    false
}

/// A rule names one directory directly under the skills directory.
fn is_plain_dir_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

fn rule_matches(rule: &SkillRule, changed_files: &[String]) -> bool {
    rule.paths.iter().any(
        |pattern| match glob::Pattern::new(pattern.trim_start_matches('/')) {
            Ok(matcher) => changed_files.iter().any(|f| matcher.matches(f)),
            Err(e) => {
                warn!(
                    "Ignoring invalid glob '{}' for skill '{}': {}",
                    pattern, rule.name, e
                );
                false
            }
        },
    )
}

/// Find all matching skills for a review's changed files.
///
/// With `rules` (`review.skills`) only the listed skills load, in that order, each when a
/// changed file matches one of its globs. Without, skill names are matched against the paths.
pub fn find_matching_skills(
    skills_dir: Option<&Path>,
    changed_files: &[String],
    rules: Option<&[SkillRule]>,
) -> Vec<LoadedSkill> {
    let dir = match skills_dir {
        Some(d) => d,
        None => return Vec::new(),
    };

    if let Some(rules) = rules {
        return rules
            .iter()
            .filter(|rule| {
                let plain = is_plain_dir_name(&rule.name);
                if !plain {
                    warn!("Ignoring skill rule with invalid name '{}'", rule.name);
                }
                plain && rule_matches(rule, changed_files)
            })
            .filter_map(|rule| {
                let skill = load_skill_from_dir(&dir.join(&rule.name));
                if skill.is_none() {
                    warn!("Skill '{}' has no SKILL.md in {:?}", rule.name, dir);
                }
                skill.map(|mut s| {
                    s.triggers = rule.paths.clone();
                    s
                })
            })
            .collect();
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut matched = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && let Some(skill) = load_skill_from_dir(&path)
            && is_skill_triggered(&skill, changed_files)
        {
            debug!("Activating fleet skill: {}", skill.name);
            matched.push(skill);
        }
    }

    // Directory order differs between runs; the size cap must drop the same skills every time.
    matched.sort_by(|a, b| a.name.cmp(&b.name));
    matched
}

/// List all available skills in the skills directory (for Web API / UI inspection).
/// With `rules`, a skill's triggers are its configured globs, and unlisted skills have none.
pub fn list_all_skills(
    skills_dir: Option<&Path>,
    rules: Option<&[SkillRule]>,
) -> Vec<SkillSummary> {
    let dir = match skills_dir {
        Some(d) => d,
        None => return Vec::new(),
    };

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut skills = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && let Some(skill) = load_skill_from_dir(&path)
        {
            let id = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&skill.name)
                .to_string();
            let triggers = match rules {
                Some(rules) => rules
                    .iter()
                    .find(|r| r.name == id)
                    .map(|r| r.paths.clone())
                    .unwrap_or_default(),
                None => skill.triggers,
            };
            skills.push(SkillSummary {
                id,
                name: skill.name,
                description: skill.description,
                triggers,
            });
        }
    }

    skills.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    skills
}

/// Format loaded skills into an authoritative guidance block for prompt injection.
/// Skills are added in order while they fit into `max_chars`; the rest are left out whole.
pub fn format_skills_for_prompt(skills: &[LoadedSkill], max_chars: usize) -> String {
    let mut body = String::new();
    let mut used = 0;
    let mut left_out = Vec::new();

    for s in skills {
        let mut block = format!("--- BEGIN SKILL: {} ---\n", s.name);
        if !s.description.is_empty() {
            block.push_str(&format!("Overview: {}\n\n", s.description));
        }
        block.push_str(&s.instructions);
        block.push_str(&format!("\n--- END SKILL: {} ---\n\n", s.name));

        let chars = block.chars().count();
        if used + chars > max_chars {
            left_out.push(s.name.as_str());
            continue;
        }
        used += chars;
        body.push_str(&block);
    }

    if !left_out.is_empty() {
        info!(
            "Skills left out of the prompt (review.max_skills_chars = {}): {}",
            max_chars,
            left_out.join(", ")
        );
    }
    if body.is_empty() {
        return String::new();
    }

    format!(
        "\nFLEET DOMAIN SKILLS & INVARIANTS (Enforce strictly):\n\
         The following official team guidelines apply to the files modified in this review:\n\n{body}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_svelte_skill_trigger() {
        let skill = LoadedSkill {
            name: "svelte-core-bestpractices".to_string(),
            description: "test".to_string(),
            instructions: "test".to_string(),
            triggers: vec![".svelte".to_string(), ".svelte.ts".to_string()],
        };

        let files = vec!["web/src/routes/+page.svelte".to_string()];
        assert!(is_skill_triggered(&skill, &files));

        let rust_files = vec!["src/main.rs".to_string()];
        assert!(!is_skill_triggered(&skill, &rust_files));
    }

    #[test]
    fn test_nix_skill_trigger() {
        let skill = LoadedSkill {
            name: "kleinbem-fleet".to_string(),
            description: "test".to_string(),
            instructions: "test".to_string(),
            triggers: vec![".nix".to_string(), "flake.lock".to_string()],
        };

        let files = vec!["hosts/nixos-nvme/default.nix".to_string()];
        assert!(is_skill_triggered(&skill, &files));
    }

    fn skill(name: &str, instructions: &str) -> LoadedSkill {
        LoadedSkill {
            name: name.to_string(),
            description: String::new(),
            instructions: instructions.to_string(),
            triggers: Vec::new(),
        }
    }

    fn rule(name: &str, paths: &[&str]) -> SkillRule {
        SkillRule {
            name: name.to_string(),
            paths: paths.iter().map(|p| p.to_string()).collect(),
        }
    }

    /// A skills directory with one SKILL.md per name.
    fn skills_dir(tag: &str, names: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("revue-skills-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for name in names {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(
                dir.join(name).join("SKILL.md"),
                format!("Guide for {name}\n"),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn size_cap_leaves_out_whole_skills_that_do_not_fit() {
        let skills = [
            skill("first", &"a".repeat(100)),
            skill("too-big", &"b".repeat(5_000)),
            skill("last", &"c".repeat(100)),
        ];
        let out = format_skills_for_prompt(&skills, 1_000);
        assert!(out.contains("BEGIN SKILL: first"));
        assert!(out.contains("BEGIN SKILL: last"));
        assert!(!out.contains("too-big"));
        assert!(out.chars().count() < 1_300);

        assert_eq!(format_skills_for_prompt(&skills, 0), "");
        assert_eq!(format_skills_for_prompt(&[], 1_000), "");
    }

    #[test]
    fn configured_rules_replace_name_matching() {
        let dir = skills_dir("rules", &["nix-style", "omarchy", "rust-style"]);
        let files = vec![
            "users/martin/omarchy.nix".to_string(),
            "flake.nix".to_string(),
        ];

        // Without rules a skill loads because its name appears in a path.
        let by_name = find_matching_skills(Some(&dir), &files, None);
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].name, "omarchy");

        let rules = [
            rule("rust-style", &["**/*.rs"]),
            rule("nix-style", &["**/*.nix"]),
        ];
        let by_rule = find_matching_skills(Some(&dir), &files, Some(&rules));
        assert_eq!(by_rule.len(), 1);
        assert_eq!(by_rule[0].name, "nix-style");
        assert_eq!(by_rule[0].triggers, vec!["**/*.nix".to_string()]);

        assert!(find_matching_skills(Some(&dir), &files, Some(&[])).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rules_cannot_reach_outside_the_skills_dir() {
        let dir = skills_dir("escape", &["inner"]);
        std::fs::write(dir.join("SKILL.md"), "top level\n").unwrap();
        let files = vec!["a.nix".to_string()];

        for name in ["..", ".", "", "inner/..", "../inner"] {
            let rules = [rule(name, &["**"])];
            assert!(
                find_matching_skills(Some(&dir.join("inner")), &files, Some(&rules)).is_empty(),
                "rule name {name:?} must be rejected"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn listing_shows_configured_globs_as_triggers() {
        let dir = skills_dir("list", &["nix-style", "other"]);
        let rules = [rule("nix-style", &["**/*.nix"])];
        let listed = list_all_skills(Some(&dir), Some(&rules));
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "nix-style");
        assert_eq!(listed[0].triggers, vec!["**/*.nix".to_string()]);
        assert!(listed[1].triggers.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
