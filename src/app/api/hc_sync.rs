use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::api::schema::{
    PaneMoveDestination, PaneMoveParams, PaneTarget, SplitDirection, TabRenameParams,
    WorkspaceRenameParams,
};
use crate::app::App;
use crate::detect::AgentState;
use crate::events::AppEvent;
use crate::hc_sync::{Snapshot, Space, Tab, Terminal};
use crate::layout::PaneId;
use crate::pane::hc::attach_command;
use crate::terminal::TerminalRuntime;

mod attach;
#[cfg(test)]
mod tests;

const SOURCE: &str = "hc-sync";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Binding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_until: Option<u64>,
    space: String,
    tab: String,
    workspace_id: String,
    tab_id: String,
    pane_id: String,
}

type Bindings = BTreeMap<String, Binding>;
type Spawn = fn(&App, PaneId, &[String]) -> io::Result<TerminalRuntime>;

fn is_viewer(runtime: &TerminalRuntime) -> bool {
    #[cfg(unix)]
    {
        runtime.is_hc_viewer()
    }
    #[cfg(not(unix))]
    {
        runtime.child_pid().is_none()
    }
}

fn tab_label(tab: &Tab) -> Option<String> {
    (!tab.name.is_empty()).then(|| tab.name.clone())
}

fn path() -> PathBuf {
    crate::session::data_dir().join("hc-sync.json")
}

fn read(path: &Path) -> io::Result<Bindings> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Bindings::new()),
        Err(e) => Err(e),
    }
}

fn save(path: &Path, bindings: &Bindings) -> io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent)?;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(bindings)?)?;
    file.sync_all()?;
    drop(file);
    crate::platform::replace_file(&tmp, path)?;
    crate::platform::sync_parent_directory(parent)
}

#[derive(Default)]
struct Groups {
    workspaces: HashMap<String, String>,
    tabs: HashMap<(String, String), String>,
}

impl Groups {
    fn register(&mut self, binding: &Binding) {
        self.workspaces
            .insert(binding.space.clone(), binding.workspace_id.clone());
        self.tabs.insert(
            (binding.space.clone(), binding.tab.clone()),
            binding.tab_id.clone(),
        );
    }

    fn destination(&self, app: &App, space: &Space, tab: &Tab) -> PaneMoveDestination {
        if let Some(id) = self
            .tabs
            .get(&(space.id.clone(), tab.id.clone()))
            .filter(|id| app.parse_tab_id(id).is_some())
        {
            return PaneMoveDestination::Tab {
                tab_id: id.clone(),
                target_pane_id: None,
                split: SplitDirection::Right,
                ratio: None,
            };
        }
        if let Some(id) = self
            .workspaces
            .get(&space.id)
            .filter(|id| app.parse_workspace_id(id).is_some())
        {
            return PaneMoveDestination::NewTab {
                workspace_id: Some(id.clone()),
                label: tab_label(tab),
            };
        }
        PaneMoveDestination::NewWorkspace {
            label: Some(space.name.clone()),
            tab_label: tab_label(tab),
        }
    }
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl App {
    pub(crate) fn start_hc_shell(
        identity: (&str, &str, &str),
        cwd: &Path,
        shell: &str,
    ) -> io::Result<Vec<String>> {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        let (workspace_id, tab_id, pane_id) = identity;
        let mut bindings = read(&path())?;
        let group = bindings.values().find(|b| b.workspace_id == workspace_id);
        let space = match group {
            Some(b) => b.space.clone(),
            None => crate::hc_sync::app_id("sp")?,
        };
        let tab = match bindings
            .values()
            .find(|b| b.tab_id == tab_id && b.workspace_id == workspace_id)
        {
            Some(b) => b.tab.clone(),
            None => crate::hc_sync::app_id("tb")?,
        };
        let mut child = Command::new(crate::hc_sync::hc_binary())
            .args(["run", "--bg", "--keep", "--json", "--no-parent", "--cwd"])
            .arg(cwd)
            .arg("--label")
            .arg(format!("herdr.space={space}"))
            .arg("--label")
            .arg(format!("herdr.tab={tab}"))
            .arg("--")
            .arg(shell)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| io::Error::other(format!("Cannot start hc: {err}")))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(io::ErrorKind::TimedOut, "hc run timed out"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "hc run failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        #[derive(serde::Deserialize)]
        struct Started {
            address: String,
        }
        let Started { address } = serde_json::from_slice(&output.stdout)?;
        let argv = attach_command(&address)?;
        bindings.insert(
            address,
            Binding {
                space,
                tab,
                workspace_id: workspace_id.into(),
                tab_id: tab_id.into(),
                pane_id: pane_id.into(),
                pending_until: Some(now_seconds() + 30),
            },
        );
        save(&path(), &bindings)?;
        Ok(argv)
    }

    /// Returns the core space and tab IDs for a public Herdr pane ID.
    pub(crate) fn synced_group(pane_id: &str) -> Option<(String, String)> {
        let bindings = read(&path())
            .inspect_err(|error| tracing::warn!(%error, "cannot read hc sync bindings"))
            .ok()?;
        let binding = bindings.into_values().find(|b| b.pane_id == pane_id)?;
        Some((binding.space, binding.tab))
    }

    /// Reconciles a complete successful collector snapshot on the server thread.
    pub(crate) fn reconcile_hc(&mut self, snapshot: Snapshot) {
        let path = path();
        let old = match read(&path) {
            Ok(old) => old,
            Err(error) => {
                tracing::warn!(%error, "cannot read hc sync bindings");
                return;
            }
        };
        let next = self.apply_hc(&snapshot, &old, Self::spawn_hc, is_viewer);
        if next != old {
            if let Err(error) = save(&path, &next) {
                tracing::error!(%error, "cannot save hc sync bindings");
            }
        }
    }

    fn apply_hc(
        &mut self,
        snapshot: &Snapshot,
        old: &Bindings,
        spawn: Spawn,
        viewer: fn(&TerminalRuntime) -> bool,
    ) -> Bindings {
        let selected = self
            .state
            .workspaces
            .get(self.state.selected)
            .map(|w| w.id.clone());
        let focused = self
            .state
            .active
            .and_then(|w| self.state.workspaces.get(w)?.focused_pane_id());
        let mode = self.state.mode;
        let mut groups = Groups::default();
        let mut owned = HashMap::new();
        let mut occupied = HashSet::new();
        for (wi, ws) in self.state.workspaces.iter().enumerate() {
            for (ti, tab) in ws.tabs.iter().enumerate() {
                for (&pane, state) in &tab.panes {
                    let Some(address) = self.hc_address(&state.attached_terminal_id, viewer) else {
                        continue;
                    };
                    occupied.insert(address.to_owned());
                    let Some(binding) = old.get(address) else {
                        continue;
                    };
                    if self.public_pane_id(wi, pane).as_ref() != Some(&binding.pane_id)
                        || self.parse_current_public_pane_id(&binding.pane_id) != Some((wi, pane))
                    {
                        continue;
                    }
                    owned.insert(address.to_owned(), pane);
                    if binding.workspace_id == ws.id
                        && self.public_tab_id(wi, ti).as_ref() == Some(&binding.tab_id)
                    {
                        groups.register(binding);
                    }
                }
            }
        }

        let mut next = Bindings::new();
        let mut changed = false;
        for space in &snapshot.spaces {
            for tab in &space.tabs {
                for terminal in &tab.terminals {
                    let address = &terminal.address;
                    if next.contains_key(address) {
                        continue;
                    }
                    let destination = groups.destination(self, space, tab);
                    let pane = if let Some(pane) = owned.remove(address) {
                        let binding = &old[address];
                        match self.reconnect_hc(pane, spawn) {
                            Ok(reconnected) => changed |= reconnected,
                            Err(error) => {
                                tracing::warn!(%error, %address, "cannot reconnect hc terminal");
                                next.insert(address.clone(), binding.clone());
                                continue;
                            }
                        }
                        match self.move_hc(pane, binding, destination) {
                            Some(moved) => changed |= moved,
                            None => {
                                changed |= self.update_hc_agent(pane, terminal);
                                next.insert(address.clone(), binding.clone());
                                continue;
                            }
                        }
                        pane
                    } else if occupied.contains(address) {
                        continue;
                    } else {
                        match self.attach_hc(address, destination, spawn) {
                            Ok(pane) => {
                                changed = true;
                                pane
                            }
                            Err(error) => {
                                tracing::warn!(%error, %address, "cannot attach hc terminal");
                                continue;
                            }
                        }
                    };
                    let Some((wi, ti, tab_id)) = self.public_location(pane) else {
                        continue;
                    };
                    let Some(pane_id) = self.public_pane_id(wi, pane) else {
                        continue;
                    };
                    let binding = Binding {
                        pending_until: None,
                        space: space.id.clone(),
                        tab: tab.id.clone(),
                        workspace_id: self.public_workspace_id(wi),
                        tab_id,
                        pane_id,
                    };
                    changed |= self.rename_hc(wi, ti, &binding, space, tab);
                    changed |= self.update_hc_agent(pane, terminal);
                    groups.register(&binding);
                    next.insert(address.clone(), binding);
                }
            }
        }
        for (address, pane) in owned {
            let binding = &old[&address];
            // A snapshot can predate the launch or arrive before the desktop adopts the shell.
            if binding
                .pending_until
                .is_some_and(|deadline| deadline > now_seconds())
            {
                next.insert(address, binding.clone());
                continue;
            }
            let Some((wi, _)) = self.find_pane(pane) else {
                continue;
            };
            if self.parse_current_public_pane_id(&binding.pane_id) != Some((wi, pane))
                || (self.state.close_pane_would_close_workspace(wi, pane)
                    && self.state.workspace_close_indices(wi) != [wi])
                || self
                    .close_pane(
                        SOURCE.into(),
                        &PaneTarget {
                            pane_id: binding.pane_id.clone(),
                        },
                    )
                    .is_err()
            {
                tracing::warn!(%address, "cannot safely detach hc pane");
                next.insert(address, binding.clone());
            } else {
                changed = true;
            }
        }
        if changed {
            if let Some((wi, ti, pane)) = focused
                .and_then(|pane| self.public_location(pane).map(|(wi, ti, _)| (wi, ti, pane)))
            {
                self.state.active = Some(wi);
                self.state.workspaces[wi].active_tab = ti;
                self.state.workspaces[wi].tabs[ti].layout.focus_pane(pane);
                self.state.mode = mode;
            }
            if let Some(wi) = selected.and_then(|id| self.parse_workspace_id(&id)) {
                self.state.selected = wi;
            }
            self.schedule_session_save();
            self.render_dirty.request_generic();
            self.render_notify.notify_one();
        }
        next
    }

    fn move_hc(
        &mut self,
        pane: PaneId,
        binding: &Binding,
        destination: PaneMoveDestination,
    ) -> Option<bool> {
        let (_, _, current_tab) = self.public_location(pane)?;
        if matches!(&destination, PaneMoveDestination::Tab {tab_id,..} if *tab_id == current_tab) {
            return Some(false);
        }
        self.handle_pane_move(
            SOURCE.into(),
            PaneMoveParams {
                pane_id: binding.pane_id.clone(),
                destination,
                focus: false,
            },
        );
        // The move API defers changes to zoomed tabs. Retry on the next snapshot.
        let (_, _, new_tab) = self.public_location(pane)?;
        (new_tab != current_tab).then_some(true)
    }

    fn hc_address(
        &self,
        id: &crate::terminal::TerminalId,
        viewer: fn(&TerminalRuntime) -> bool,
    ) -> Option<&str> {
        let terminal = self.state.terminals.get(id)?;
        let argv = terminal.launch_argv.as_ref()?;
        // A restored local shell may retain public IDs or launch metadata.
        if terminal.respawn_shell_on_exit
            || !self
                .terminal_runtimes
                .get(id)
                .map_or(terminal.restore_error.is_some(), viewer)
        {
            return None;
        }
        crate::pane::hc::target(argv).ok().flatten()
    }

    fn public_location(&self, pane: PaneId) -> Option<(usize, usize, String)> {
        let (wi, _) = self.find_pane(pane)?;
        let ti = self.state.workspaces[wi].find_tab_index_for_pane(pane)?;
        Some((wi, ti, self.public_tab_id(wi, ti)?))
    }

    fn rename_hc(
        &mut self,
        wi: usize,
        ti: usize,
        binding: &Binding,
        space: &Space,
        tab: &Tab,
    ) -> bool {
        let mut changed = false;
        if self.state.workspaces[wi].custom_name.as_ref() != Some(&space.name) {
            self.handle_workspace_rename(
                SOURCE.into(),
                WorkspaceRenameParams {
                    workspace_id: binding.workspace_id.clone(),
                    label: space.name.clone(),
                },
            );
            changed = true;
        }
        if self.state.workspaces[wi].tabs[ti].custom_name != tab_label(tab) {
            if tab.name.is_empty() {
                self.state.workspaces[wi].tabs[ti].custom_name = None;
                return true;
            }
            self.handle_tab_rename(
                SOURCE.into(),
                TabRenameParams {
                    tab_id: binding.tab_id.clone(),
                    label: tab.name.clone(),
                },
            );
            changed = true;
        }
        changed
    }

    fn update_hc_agent(&mut self, pane_id: PaneId, terminal: &Terminal) -> bool {
        let current = self
            .find_pane(pane_id)
            .and_then(|(_, p)| self.state.terminals.get(&p.attached_terminal_id))
            .and_then(|t| t.hook_authority.as_ref())
            .filter(|hook| hook.source == SOURCE);
        let status = terminal
            .status
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let state = match status.as_str() {
            "working" | "running" | "busy" => AgentState::Working,
            "blocked" | "waiting" | "needs_input" => AgentState::Blocked,
            "idle" | "done" => AgentState::Idle,
            _ => AgentState::Unknown,
        };
        let event = match terminal.agent.as_deref().filter(|s| !s.is_empty()) {
            Some(label) if current.is_some_and(|h| h.agent_label == label && h.state == state) => {
                return self.sync_hc_seen(pane_id, &status)
            }
            Some(label) => AppEvent::HookStateReported {
                pane_id,
                source: SOURCE.into(),
                agent_label: label.into(),
                state,
                message: None,
                seq: None,
                session_ref: None,
            },
            None if current.is_some() => AppEvent::HookAuthorityCleared {
                pane_id,
                source: Some(SOURCE.into()),
                seq: None,
            },
            None => return false,
        };
        self.handle_internal_event(event);
        if terminal
            .agent
            .as_deref()
            .is_some_and(|label| !label.is_empty())
        {
            self.sync_hc_seen(pane_id, &status);
        }
        true
    }

    // The TUI represents both done and idle as Idle, distinguished by the seen bit.
    fn sync_hc_seen(&mut self, pane_id: PaneId, status: &str) -> bool {
        let seen = match status {
            "done" => false,
            "idle" => true,
            _ => return false,
        };
        let Some(pane) = self
            .state
            .workspaces
            .iter_mut()
            .find_map(|ws| ws.pane_state_mut(pane_id))
        else {
            return false;
        };
        std::mem::replace(&mut pane.seen, seen) != seen
    }
}
