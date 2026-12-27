//! DeepSeek Harness loads a shared Cordis patch after each profile's own patch.
//! A standalone server row leaves the profile's entire mcp-manager.servers map intact.
use super::{read_mcp_config, McpPatch};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const FILE: &str = "cordis.patch.yml";
const ID: &str = "mcp-server-engram";
const PLUGIN: &str = "@deepseek-ai/dsh-mcp-manager/server";

impl McpPatch {
    pub(super) fn prepare_dsh(dir: &Path, entry: &Value) -> Result<Self> {
        for profile in ["desktop", "web"] {
            let path = dir.join("profiles").join(profile).join(FILE);
            if path.try_exists()?
                && parse(&fs::read_to_string(&path)?, &path)?
                    .iter()
                    .any(conflicts)
            {
                bail!(
                    "Engram MCP already configured in {}; use --no-mcp",
                    path.display()
                );
            }
        }
        let path = dir.join(FILE);
        let original = read_mcp_config(&path)?;
        let raw = original.as_deref().unwrap_or_default();
        let mut rows = parse(raw, &path)?;
        let row = json!({"insert": [{"id": ID, "name": PLUGIN, "config": entry}]});
        let mut updated = raw.to_owned();
        let mut found = false;
        for old in &mut rows {
            if !conflicts(old) {
                continue;
            }
            if !found && *old == row {
                found = true;
                continue;
            }
            let config = &old["insert"][0]["config"];
            // Only update paths in a generated row. Preserve user-authored
            // configurations, comments, YAML tags and extra environment variables.
            let block = render(config);
            let mut previous = entry.clone();
            previous["command"] = config["command"].clone();
            previous["args"][1] = config["args"][1].clone();
            previous["args"][3] = config["args"][3].clone();
            previous["env"]["DSH_HOME"] = config["env"]["DSH_HOME"].clone();
            if found || previous != *config || !raw.contains(&block) {
                bail!(
                    "Engram MCP conflicts with an existing row in {}; use --no-mcp",
                    path.display()
                );
            }
            updated = raw.replacen(&block, &render(entry), 1);
            *old = row.clone();
            found = true;
        }
        if !found {
            if rows.is_empty() {
                // DSH's default template is a comment header followed by [].
                updated.clear();
                for line in raw.split_inclusive('\n') {
                    updated.push_str(line.trim_start().strip_prefix("[]").unwrap_or(line));
                }
            }
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&render(entry));
            rows.push(row);
        }
        // Fail closed on unsupported layouts such as multi-document or inline
        // sequences, even when the resulting YAML would still be parseable.
        if parse(&updated, &path)? != rows {
            bail!("cannot safely merge {}; use --no-mcp", path.display());
        }
        Ok(Self {
            path,
            original,
            updated,
        })
    }
}

fn parse(raw: &str, path: &Path) -> Result<Vec<Value>> {
    if raw
        .lines()
        .all(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
    {
        return Ok(Vec::new());
    }
    // Never echo parser diagnostics containing credentials from other servers.
    match serde_saphyr::from_str::<Vec<Value>>(raw) {
        Ok(rows) if rows.iter().all(Value::is_object) => Ok(rows),
        _ => bail!(
            "expected a YAML patch list in {}; refusing to overwrite",
            path.display()
        ),
    }
}

fn conflicts(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            value["id"] == ID
                || value["serverName"] == "engram"
                || value["servers"].get("engram").is_some()
                || map.values().any(conflicts)
        }
        Value::Array(items) => items.iter().any(conflicts),
        _ => false,
    }
}

fn render(config: &Value) -> String {
    format!("- insert:\n    - id: {ID}\n      name: '{PLUGIN}'\n      config: {config}\n")
}
