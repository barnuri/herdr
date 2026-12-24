use super::{attach_command, App, PaneId, PaneMoveDestination, TerminalRuntime};
use crate::api::schema::{EventData, EventEnvelope, EventKind};
use crate::pane::{AgentDetection, PaneLaunchEnv, PaneState};
use crate::terminal::{TerminalId, TerminalState};
use crate::workspace::{MovedPane, Workspace};
use ratatui::layout::Direction;
use std::io;

impl App {
    pub(super) fn reconnect_hc(&mut self, pane: PaneId, spawn: super::Spawn) -> io::Result<bool> {
        let (_, state) = self.find_pane(pane).ok_or(io::ErrorKind::NotFound)?;
        let id = &state.attached_terminal_id;
        if self.terminal_runtimes.get(id).is_some() {
            return Ok(false);
        }
        let terminal = self
            .state
            .terminals
            .get(id)
            .ok_or(io::ErrorKind::NotFound)?;
        let argv = terminal
            .launch_argv
            .as_deref()
            .ok_or(io::ErrorKind::InvalidData)?;
        let runtime = spawn(self, pane, argv)?;
        let id = id.clone();
        self.state
            .terminals
            .get_mut(&id)
            .ok_or(io::ErrorKind::NotFound)?
            .restore_error = None;
        self.terminal_runtimes.insert(id, runtime);
        Ok(true)
    }

    pub(super) fn spawn_hc(&self, pane: PaneId, argv: &[String]) -> io::Result<TerminalRuntime> {
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        TerminalRuntime::spawn_argv_command(
            pane,
            rows,
            cols,
            crate::session::data_dir(),
            argv,
            &PaneLaunchEnv::default(),
            AgentDetection::Disabled,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.pane_host_terminal_appearance(),
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        )
    }

    pub(super) fn attach_hc(
        &mut self,
        address: &str,
        destination: PaneMoveDestination,
        spawn: super::Spawn,
    ) -> io::Result<PaneId> {
        let argv = attach_command(address)?;
        let pane_id = PaneId::alloc();
        let id = TerminalId::alloc();
        let cwd = self.resolve_new_terminal_cwd(None);
        let runtime = spawn(self, pane_id, &argv)?;
        let terminal = TerminalState::new(id.clone(), cwd.clone()).with_launch_argv(argv);
        let moved = MovedPane {
            pane_id,
            pane_state: PaneState::new(id.clone()),
        };
        let (wi, ti) = match &destination {
            PaneMoveDestination::NewWorkspace { label, tab_label } => {
                let ws = Workspace::from_existing_pane(
                    label.clone(),
                    tab_label.clone(),
                    cwd,
                    moved,
                    self.event_tx.clone(),
                    self.render_notify.clone(),
                    self.render_dirty.clone(),
                );
                self.state.workspaces.push(ws);
                (self.state.workspaces.len() - 1, 0)
            }
            PaneMoveDestination::NewTab {
                workspace_id,
                label,
            } => {
                let wi = workspace_id
                    .as_deref()
                    .and_then(|id| self.parse_workspace_id(id))
                    .ok_or(io::ErrorKind::NotFound)?;
                let ti = self.state.workspaces[wi].create_tab_from_existing_pane(
                    moved,
                    label.clone(),
                    self.event_tx.clone(),
                    self.render_notify.clone(),
                    self.render_dirty.clone(),
                );
                (wi, ti)
            }
            PaneMoveDestination::Tab { tab_id, .. } => {
                let (wi, ti) = self.parse_tab_id(tab_id).ok_or(io::ErrorKind::NotFound)?;
                let ws = &mut self.state.workspaces[wi];
                let target = ws.tabs[ti].root_pane;
                let zoomed = ws.tabs[ti].zoomed;
                ws.insert_moved_pane_into_tab(ti, target, moved, Direction::Horizontal, 0.5, false)
                    .map_err(|_| io::Error::other("hc split failed"))?;
                ws.tabs[ti].zoomed = zoomed;
                (wi, ti)
            }
        };
        self.terminal_runtimes.insert(id.clone(), runtime);
        self.state.terminals.insert(id, terminal);
        self.state.remove_alias_shadowed_by_new_pane(pane_id);
        if self.state.active.is_none() {
            self.state.switch_workspace(wi);
        }
        match destination {
            PaneMoveDestination::NewWorkspace { .. } => self.emit_workspace_open_events(wi),
            PaneMoveDestination::NewTab { .. } => self.emit_tab_created_events(wi, ti),
            PaneMoveDestination::Tab { .. } => {
                if let Some(pane) = self.pane_info(wi, pane_id) {
                    self.emit_event(EventEnvelope {
                        event: EventKind::PaneCreated,
                        data: EventData::PaneCreated { pane },
                    });
                }
                self.emit_layout_updated_event(wi, ti);
            }
        }
        Ok(pane_id)
    }
}
