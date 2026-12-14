use anyhow::{bail, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedSkill {
    pub name: String,
    pub description: String,
    pub content: String,
    pub enabled: bool,
    pub path: String,
}

fn sanitize_skill_name(raw: &str) -> Result<String> {
    static RE_NAME: OnceLock<Regex> = OnceLock::new();
    let trimmed = raw.trim();
    let re = RE_NAME.get_or_init(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$").unwrap());
    if !re.is_match(trimmed) || trimmed.contains("..") {
        bail!(
            "Invalid skill name '{}': use alphanumeric, '.', '_' or '-'",
            raw
        );
    }
    Ok(trimmed.to_string())
}

fn resolve_skill_dir(skills_dir: &Path, name: &str) -> Result<String> {
    let trimmed = name.trim();
    if !trimmed.is_empty()
        && !trimmed.starts_with('.')
        && !trimmed.contains(['/', '\\'])
        && !trimmed.contains("..")
        && skills_dir.join(trimmed).join("SKILL.md").is_file()
    {
        return Ok(trimmed.to_string());
    }
    sanitize_skill_name(name)
}

fn unwrap_outer_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

fn parse_skill_md(
    name_fallback: &str,
    path: &Path,
    raw: &str,
    meta_enabled: Option<bool>,
) -> SharedSkill {
    let mut name = name_fallback.to_string();
    let mut description = String::new();
    let mut enabled = meta_enabled.unwrap_or(true);
    let mut body = raw.to_string();

    if let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    {
        if let Some(end_idx) = rest.find("\n---") {
            let fm = &rest[..end_idx];
            body = rest[end_idx + 4..]
                .trim_start_matches(['\r', '\n'])
                .to_string();
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_lowercase();
                    let val = unwrap_outer_quotes(v);
                    match key.as_str() {
                        "name" if !val.is_empty() => name = val.to_string(),
                        "description" => description = val.to_string(),
                        "enabled" if meta_enabled.is_none() => {
                            enabled = !matches!(val.to_lowercase().as_str(), "false" | "0" | "no");
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    SharedSkill {
        name,
        description,
        content: body,
        enabled,
        path: path.to_string_lossy().to_string(),
    }
}

pub fn list_skills(skills_dir: &Path) -> Vec<SharedSkill> {
    let mut items = Vec::new();
    let Ok(rd) = std::fs::read_dir(skills_dir) else {
        return items;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if !p.is_dir() {
            continue;
        }
        let skill_md = p.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let folder_name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if folder_name.starts_with('.') {
            continue;
        }
        let raw = std::fs::read_to_string(&skill_md).unwrap_or_default();
        let disabled_marker = p.join(".disabled").exists();
        let mut sk = parse_skill_md(&folder_name, &skill_md, &raw, Some(!disabled_marker));
        if sk.name.trim().is_empty() {
            sk.name = folder_name;
        }
        items.push(sk);
    }
    items
}

pub fn get_skill(skills_dir: &Path, name: &str) -> Option<SharedSkill> {
    let safe = resolve_skill_dir(skills_dir, name).ok()?;
    let skill_md = skills_dir.join(&safe).join("SKILL.md");
    if !skill_md.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(&skill_md).ok()?;
    let disabled_marker = skills_dir.join(&safe).join(".disabled").exists();
    Some(parse_skill_md(&safe, &skill_md, &raw, Some(!disabled_marker)))
}

pub fn save_skill(
    skills_dir: &Path,
    name: &str,
    description: &str,
    content: &str,
    enabled: bool,
) -> Result<SharedSkill> {
    let safe = sanitize_skill_name(name)?;
    let dir = skills_dir.join(&safe);
    std::fs::create_dir_all(&dir)?;
    let skill_md = dir.join("SKILL.md");
    let clean_desc = description.replace(['\r', '\n'], " ").replace('"', "'");
    let formatted = format!(
        "---\nname: {}\ndescription: \"{}\"\n---\n\n{}\n",
        safe,
        clean_desc,
        content.trim()
    );
    std::fs::write(&skill_md, formatted)?;
    let disabled_flag = dir.join(".disabled");
    if enabled {
        let _ = std::fs::remove_file(&disabled_flag);
    } else {
        let _ = std::fs::write(&disabled_flag, "disabled\n");
    }
    Ok(SharedSkill {
        name: safe,
        description: description.to_string(),
        content: content.trim().to_string(),
        enabled,
        path: skill_md.to_string_lossy().to_string(),
    })
}

pub fn set_skill_enabled(skills_dir: &Path, name: &str, enabled: bool) -> Result<Option<SharedSkill>> {
    let safe = resolve_skill_dir(skills_dir, name)?;
    let dir = skills_dir.join(&safe);
    if !dir.join("SKILL.md").is_file() {
        return Ok(None);
    }
    let disabled_flag = dir.join(".disabled");
    if enabled {
        let _ = std::fs::remove_file(&disabled_flag);
    } else {
        let _ = std::fs::write(&disabled_flag, "disabled\n");
    }
    Ok(get_skill(skills_dir, &safe))
}

pub fn delete_skill(skills_dir: &Path, name: &str) -> Result<bool> {
    let safe = resolve_skill_dir(skills_dir, name)?;
    let dir = skills_dir.join(&safe);
    if !dir.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(true)
}

pub fn render_skills_system_prompt(skills_dir: &Path) -> String {
    render_skills_system_prompt_budget(skills_dir, 16_000)
}

pub fn render_skills_system_prompt_budget(skills_dir: &Path, max_chars: usize) -> String {
    let enabled: Vec<SharedSkill> = list_skills(skills_dir)
        .into_iter()
        .filter(|s| s.enabled)
        .collect();
    if enabled.is_empty() {
        return String::new();
    }
    let closing = "</shared_skills>";
    let budget = max_chars.saturating_sub(closing.len() + 2);
    let mut lines = vec![
        "<shared_skills>".to_string(),
        "## Shared Workspace Skills".to_string(),
        "Apply relevant enabled skills when helpful:".to_string(),
    ];
    let mut used: usize = lines.iter().map(|s| s.chars().count() + 1).sum();
    for sk in enabled {
        let header = format!("\n### Skill: {} ({})", sk.name, sk.path);
        let desc = if sk.description.trim().is_empty() {
            String::new()
        } else {
            format!("\n{}", sk.description.trim())
        };
        let raw_body = sk.content.trim();
        let body = if raw_body.chars().count() > 2500 {
            let clip: String = raw_body.chars().take(2500).collect();
            format!("{}\n...[truncated; read full SKILL.md if needed]...", clip)
        } else {
            raw_body.to_string()
        };
        let block = if body.is_empty() {
            format!("{}{}", header, desc)
        } else {
            format!("{}{}\n{}", header, desc, body)
        };
        let block_chars = block.chars().count() + 1;
        if used + block_chars > budget {
            let summary = format!("\n- {} ({}): {}", sk.name, sk.path, sk.description.trim());
            let sum_chars = summary.chars().count() + 1;
            if used + sum_chars <= budget {
                used += sum_chars;
                lines.push(summary);
            } else {
                break;
            }
            continue;
        }
        used += block_chars;
        lines.push(block);
    }
    lines.push(closing.to_string());
    lines.join("\n")
}
