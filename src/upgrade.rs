//! `axe upgrade`: the install that owns this binary brings it to the latest.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

/// Where a source install gets its script, the one `README.md` names.
const INSTALL_SH: &str = "https://raw.githubusercontent.com/qxphq/axe/main/install.sh";

pub fn run() -> Result<String, String> {
    let exe = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map_err(|e| format!("current exe: {e}"))?;
    if exe.starts_with("/nix/store") {
        nix(&exe)
    } else if exe.starts_with("/usr/") {
        // The distro's tree: its package owns the binary, and its package
        // manager is the only upgrade that keeps the database honest.
        Err(format!(
            "{} belongs to the system package manager; upgrade it there",
            exe.display()
        ))
    } else {
        installer()
    }
}

/// A store binary belongs to a profile element; upgrading that element is the
/// only upgrade that keeps the profile and the store in agreement.
fn nix(exe: &Path) -> Result<String, String> {
    let listed = Command::new("nix")
        .args(["profile", "list", "--json"])
        .output()
        .map_err(|e| format!("nix profile list: {e}"))?;
    if !listed.status.success() {
        return Err(format!(
            "nix profile list: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        ));
    }
    let doc: Value =
        serde_json::from_slice(&listed.stdout).map_err(|e| format!("nix profile list: {e}"))?;
    let name = owner(&doc, exe).ok_or_else(|| {
        format!(
            "{} is not in a nix profile; upgrade it where it is declared",
            exe.display()
        )
    })?;
    let status = Command::new("nix")
        .args(["profile", "upgrade"])
        .arg(&name)
        .status()
        .map_err(|e| format!("nix profile upgrade: {e}"))?;
    if !status.success() {
        return Err(format!("nix profile upgrade {name}: {status}"));
    }
    Ok(format!("upgraded the nix profile element {name}"))
}

/// The element whose store path holds this binary. The map is keyed by name;
/// an older nix lists the elements as an array whose entries may name
/// themselves.
fn owner(doc: &Value, exe: &Path) -> Option<String> {
    let elements = doc.get("elements")?;
    let pairs: Vec<(String, &Value)> = match elements {
        Value::Object(map) => map.iter().map(|(name, v)| (name.clone(), v)).collect(),
        Value::Array(list) => list
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let name = v["name"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| i.to_string());
                (name, v)
            })
            .collect(),
        _ => return None,
    };
    pairs.into_iter().find_map(|(name, element)| {
        let paths = element["storePaths"].as_array()?;
        paths
            .iter()
            .filter_map(Value::as_str)
            .any(|path| exe.starts_with(path))
            .then_some(name)
    })
}

/// Every other install is the cargo build `install.sh` put in place, so the
/// same script, asked again, is the upgrade: it rebuilds from the repository
/// and replaces the binary only once the new one runs.
fn installer() -> Result<String, String> {
    let out = Command::new("curl")
        .args(["-fsSL", INSTALL_SH])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl {INSTALL_SH}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    run_script(&String::from_utf8_lossy(&out.stdout))?;
    Ok("upgraded through install.sh".to_string())
}

/// The script is the shell's stdin and its exit status is the script's own:
/// a pipeline would report the last command and hide a failed download.
fn run_script(script: &str) -> Result<(), String> {
    let mut child = Command::new("sh")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("sh: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes());
    }
    let status = child.wait().map_err(|e| format!("sh: {e}"))?;
    if !status.success() {
        return Err(format!("install.sh: {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_element_holding_the_exe_is_named() {
        let doc = json!({
            "version": 3,
            "elements": {
                "nix": { "storePaths": ["/nix/store/aaa-nix-2.35.2"] },
                "axe": { "storePaths": ["/nix/store/bbb-axe-0.60.20"] },
            }
        });
        let exe = Path::new("/nix/store/bbb-axe-0.60.20/bin/.axe-wrapped");
        assert_eq!(owner(&doc, exe).as_deref(), Some("axe"));
        let other = Path::new("/nix/store/ccc-something/bin/axe");
        assert_eq!(owner(&doc, other), None);
    }

    #[test]
    fn the_listed_array_shape_is_read_too() {
        let doc = json!({
            "elements": [
                { "name": "hello", "storePaths": ["/nix/store/aaa-hello"] },
                { "name": "axe", "storePaths": ["/nix/store/bbb-axe"] },
            ]
        });
        assert_eq!(
            owner(&doc, Path::new("/nix/store/bbb-axe/bin/axe")).as_deref(),
            Some("axe")
        );
    }

    #[test]
    fn a_script_that_fails_fails_the_upgrade() {
        assert!(run_script("exit 3\n").is_err());
        assert!(run_script("true\n").is_ok());
    }
}
