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

    // Limit body to top 150 lines so context window remains fast and crisp
    let trimmed_body: String = body.lines().take(150).collect::<Vec<_>>().join("\n");

    Some(LoadedSkill {
        name,
        description,
        instructions: trimmed_body,
        triggers: Vec::new(),
    })
}

#[derive(Deserialize, Default)]
struct SkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
}

/// Parse YAML frontmatter (between unindented `---` markers)
fn parse_frontmatter(content: &str, fallback_name: &str) -> (String, String, String) {
    let mut lines = content.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return (
            fallback_name.to_string(),
            String::new(),
            content.to_string(),
        );
    }

    let mut fm_lines = Vec::new();
    let mut body_lines = Vec::new();
    let mut found_closing = false;

    for line in lines {
        if !found_closing {
            if line.trim_end() == "---" {
                found_closing = true;
            } else {
                fm_lines.push(line);
            }
        } else {
            body_lines.push(line);
        }
    }

    if !found_closing {
        return (
            fallback_name.to_string(),
            String::new(),
            content.to_string(),
        );
    }

    let fm_yaml = fm_lines.join("\n");
    let parsed: SkillFrontmatter = serde_saphyr::from_str(&fm_yaml).unwrap_or_default();
    let name = parsed
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let description = parsed
        .description
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    (name, description, body_lines.join("\n"))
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

/// Skills for a review: each `review.skills` rule whose globs match a changed file, in
/// configured order. Nothing loads without a rule, whatever the skills directory holds.
pub fn find_matching_skills(
    skills_dir: Option<&Path>,
    changed_files: &[String],
    rules: &[SkillRule],
) -> Vec<LoadedSkill> {
    let Some(dir) = skills_dir else {
        return Vec::new();
    };

    // Two rules may name the same skill; it still goes into the prompt once.
    let mut seen = std::collections::HashSet::new();
    rules
        .iter()
        .filter(|rule| {
            let plain = is_plain_dir_name(&rule.name);
            if !plain {
                warn!("Ignoring skill rule with invalid name '{}'", rule.name);
            }
            plain && rule_matches(rule, changed_files) && seen.insert(rule.name.as_str())
        })
        .filter_map(|rule| {
            let skill = load_skill_from_dir(&dir.join(&rule.name));
            if skill.is_none() {
                warn!("Skill '{}' has no SKILL.md in {:?}", rule.name, dir);
            }
            skill.map(|mut s| {
                debug!("Activating skill: {}", s.name);
                s.triggers = rule.paths.clone();
                s
            })
        })
        .collect()
}

/// List all available skills in the skills directory (for Web API / UI inspection).
/// A skill's triggers are its configured globs; skills without a rule have none and never load.
pub fn list_all_skills(skills_dir: Option<&Path>, rules: &[SkillRule]) -> Vec<SkillSummary> {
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
            // The dashboard keys its list by trigger, so each glob appears once.
            let mut triggers: Vec<String> = Vec::new();
            for path in rules.iter().filter(|r| r.name == id).flat_map(|r| &r.paths) {
                if !triggers.contains(path) {
                    triggers.push(path.clone());
                }
            }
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
        "\nDOMAIN SKILLS & INVARIANTS (Enforce strictly):\n\
         The following official team guidelines apply to the files modified in this review:\n\n{body}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn only_configured_rules_load_skills() {
        let dir = skills_dir("rules", &["nix-style", "omarchy", "rust-style"]);
        let files = vec![
            "users/martin/omarchy.nix".to_string(),
            "flake.nix".to_string(),
        ];

        // A skill whose name appears in a path does not load on its own.
        assert!(find_matching_skills(Some(&dir), &files, &[]).is_empty());

        let rules = [
            rule("rust-style", &["**/*.rs"]),
            rule("nix-style", &["**/*.nix"]),
            rule("missing", &["**"]),
        ];
        let matched = find_matching_skills(Some(&dir), &files, &rules);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "nix-style");
        assert_eq!(matched[0].triggers, vec!["**/*.nix".to_string()]);

        // `**/` also covers files at the repository root.
        let root_only = vec!["flake.nix".to_string()];
        assert_eq!(
            find_matching_skills(Some(&dir), &root_only, &rules).len(),
            1
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_skill_named_by_two_rules_loads_once() {
        let dir = skills_dir("dup", &["nix-style"]);
        let rules = [
            rule("nix-style", &["**/*.nix"]),
            rule("nix-style", &["**/flake.lock", "**/*.nix"]),
        ];
        let files = vec!["flake.nix".to_string(), "flake.lock".to_string()];

        assert_eq!(find_matching_skills(Some(&dir), &files, &rules).len(), 1);
        let listed = list_all_skills(Some(&dir), &rules);
        assert_eq!(listed[0].triggers, vec!["**/*.nix", "**/flake.lock"]);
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
                find_matching_skills(Some(&dir.join("inner")), &files, &rules).is_empty(),
                "rule name {name:?} must be rejected"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn listing_shows_configured_globs_as_triggers() {
        let dir = skills_dir("list", &["nix-style", "other"]);
        let rules = [rule("nix-style", &["**/*.nix"])];
        let listed = list_all_skills(Some(&dir), &rules);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "nix-style");
        assert_eq!(listed[0].triggers, vec!["**/*.nix".to_string()]);
        assert!(listed[1].triggers.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn frontmatter_parses_yaml_quoted_names_and_folded_descriptions() {
        let md = "---\nname: \"svelte-code-writer\"\ndescription: >-\n  CLI tools for Svelte 5\n  documentation lookup.\n---\n# Body\nKeep runes clean.\n";
        let (name, desc, body) = parse_frontmatter(md, "fallback-dir");
        assert_eq!(name, "svelte-code-writer");
        assert_eq!(desc, "CLI tools for Svelte 5 documentation lookup.");
        assert_eq!(body, "# Body\nKeep runes clean.");

        let missing_name = "---\ndescription: |\n  Line one\n  Line two\n---\nInstructions here";
        let (fallback, literal_desc, body2) = parse_frontmatter(missing_name, "my-skill");
        assert_eq!(fallback, "my-skill");
        assert_eq!(literal_desc, "Line one\nLine two");
        assert_eq!(body2, "Instructions here");

        let indented_dashes =
            "---\nname: Guide\ndescription: |\n  Before\n  ---\n  After\n---\nBody\n";
        let (guide_name, guide_desc, guide_body) = parse_frontmatter(indented_dashes, "fallback");
        assert_eq!(guide_name, "Guide");
        assert_eq!(guide_desc, "Before\n---\nAfter");
        assert_eq!(guide_body, "Body");
    }
}
