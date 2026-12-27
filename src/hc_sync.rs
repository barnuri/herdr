use serde::{de::DeserializeOwned, Deserialize};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub spaces: Vec<Space>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Space {
    pub id: String,
    pub name: String,
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Tab {
    pub id: String,
    pub name: String,
    pub terminals: Vec<Terminal>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Terminal {
    #[serde(rename = "terminal")]
    pub address: String,
    #[serde(rename = "app")]
    pub agent: Option<String>,
    pub status: Option<String>,
}

#[derive(Deserialize)]
struct Layout {
    spaces: Vec<AppSpace>,
}

#[derive(Deserialize)]
struct AppSpace {
    machine: Option<String>,
    #[serde(flatten)]
    space: Space,
}

#[derive(Deserialize)]
struct Inventory {
    terminals: Vec<CoreTerminal>,
}

#[derive(Deserialize)]
struct CoreTerminal {
    address: String,
    state: String,
    agent: Option<String>,
    status: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// Read the app layout and the local core's live and hidden terminal lists.
/// Returns an error if any required listing fails or is incomplete.
pub(crate) async fn collect() -> io::Result<Snapshot> {
    let app = binary("HERDR_APP_BIN_PATH", "herdr-app");
    let hc = hc_binary();
    let (layout, core, orch, skill, hidden) = tokio::try_join!(
        listing(&app, &["ls"]),
        listing(&hc, &["ls", "--json"]),
        listing(&hc, &["ls", "--json", "--label", "orch=1"]),
        listing(&hc, &["ls", "--json", "--label", "orch-skill=1"]),
        listing(&hc, &["ls", "--json", "--label", "herdr.hide=1"]),
    )?;
    snapshot(layout, core, [orch, skill, hidden])
}

pub(crate) fn app_id(prefix: &str) -> io::Result<String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    Ok(format!("{prefix}{nanos:024x}{:08x}", std::process::id()))
}

pub(crate) fn hc_binary() -> std::ffi::OsString {
    binary("HC_BIN_PATH", "hc")
}

fn binary(key: &str, default: &str) -> std::ffi::OsString {
    if let Some(path) = std::env::var_os(key).filter(|value| !value.is_empty()) {
        return path;
    }
    // A service can inherit a PATH that omits the directory containing Herdr.
    let name = format!("{default}{}", std::env::consts::EXE_SUFFIX);
    if std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(&name).is_file()))
    {
        return default.into();
    }
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(name))
        .filter(|path| path.is_file())
        .map_or_else(|| default.into(), |path| path.into_os_string())
}

async fn listing<T: DeserializeOwned>(binary: &OsStr, args: &[&str]) -> io::Result<T> {
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{command:?} timed out")))?
        .map_err(|e| io::Error::new(e.kind(), format!("{command:?}: {e}")))?;
    if !output.status.success() {
        return Err(io::Error::other(format!("{command:?}: {}", output.status)));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{command:?}: {e}")))
}

fn snapshot(layout: Layout, core: Inventory, hidden: [Inventory; 3]) -> io::Result<Snapshot> {
    let mut live = HashMap::new();
    for terminal in &core.terminals {
        if local_address(&terminal.address)? && terminal.state == "live" {
            live.insert(terminal.address.as_str(), terminal);
        }
    }
    for terminal in hidden.iter().flat_map(|list| &list.terminals) {
        if local_address(&terminal.address)? {
            live.remove(terminal.address.as_str());
        }
    }

    let mut spaces = Vec::new();
    let mut space_ids = HashSet::new();
    let mut tab_ids = HashSet::new();
    for AppSpace { machine, mut space } in layout.spaces {
        if machine.is_some_and(|name| !name.is_empty()) {
            continue;
        }
        check_id(&space.id, &mut space_ids)?;
        for tab in &mut space.tabs {
            check_id(&tab.id, &mut tab_ids)?;
            filter_tab(tab, &live)?;
        }
        for tab in &space.tabs {
            for terminal in &tab.terminals {
                live.remove(terminal.address.as_str());
            }
        }
        space.tabs.retain(|tab| !tab.terminals.is_empty());
        if !space.tabs.is_empty() {
            spaces.push(space);
        }
    }
    spaces.extend(unplaced(&core, &live));
    Ok(Snapshot { spaces })
}

/// Live local terminals that no app tab holds, one space per folder and one tab per terminal.
fn unplaced(core: &Inventory, live: &HashMap<&str, &CoreTerminal>) -> Vec<Space> {
    let mut spaces: Vec<Space> = Vec::new();
    for terminal in core.terminals.iter().filter(|t| live.contains_key(t.address.as_str())) {
        let cwd = terminal.cwd.as_deref().unwrap_or_default();
        let id = synthetic_id("hc-", cwd);
        let index = match spaces.iter().position(|s| s.id == id) {
            Some(index) => index,
            None => {
                let name = Path::new(cwd)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "hc".into());
                spaces.push(Space { id, name, tabs: Vec::new() });
                spaces.len() - 1
            }
        };
        spaces[index].tabs.push(Tab {
            id: format!("hc-{}", terminal.address),
            name: terminal.agent.clone().unwrap_or_default(),
            terminals: vec![Terminal {
                address: terminal.address.clone(),
                agent: terminal.agent.clone().filter(|_| terminal.status.is_some()),
                status: terminal.status.clone(),
            }],
        });
    }
    spaces
}

fn synthetic_id(prefix: &str, value: &str) -> String {
    let mut id: String = prefix.into();
    id.extend(value.chars().map(|c| {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }
    }));
    id.truncate(128);
    id
}

fn filter_tab(tab: &mut Tab, live: &HashMap<&str, &CoreTerminal>) -> io::Result<()> {
    // The app numbers unnamed tabs by their current position.
    if tab.name.bytes().all(|b| b.is_ascii_digit()) {
        tab.name.clear();
    }
    for terminal in &mut tab.terminals {
        if !local_address(&terminal.address)? {
            continue;
        }
        let Some(core) = live.get(terminal.address.as_str()) else {
            continue;
        };
        // hc also calls ordinary shells agents, but gives them no status.
        if terminal.agent.as_deref().is_none_or(str::is_empty) {
            terminal.agent = core.agent.clone().filter(|_| core.status.is_some());
            terminal.status.clone_from(&core.status);
        } else if terminal.status.is_none() && terminal.agent == core.agent {
            terminal.status.clone_from(&core.status);
        }
    }
    tab.terminals
        .retain(|t| live.contains_key(t.address.as_str()));
    Ok(())
}

fn check_id(id: &str, seen: &mut HashSet<String>) -> io::Result<()> {
    if !(1..=128).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !seen.insert(id.to_owned())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid or duplicate app id",
        ));
    }
    Ok(())
}

fn local_address(address: &str) -> io::Result<bool> {
    if address.contains('/') {
        return Ok(false);
    }
    if address.len() > 128
        || !address.strip_prefix('t').is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid local hc address",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
