use crate::api::schema::{Method, PaneCurrentParams, Request};
use std::{io, process::Command};

fn app_id(prefix: &str) -> io::Result<String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    Ok(format!("{prefix}{nanos:024x}{:08x}", std::process::id()))
}

pub(super) fn run(args: &[String]) -> io::Result<i32> {
    if !args.is_empty() {
        eprintln!("usage: herdr terminal new-hc");
        return Ok(2);
    }
    let config = crate::config::Config::load().config.terminal;
    if !config.hc_sync || crate::session::active_name().is_some() || super::target::is_remote() {
        return Err(io::Error::other(
            "new-hc requires terminal.hc_sync in the default local session",
        ));
    }
    let caller_pane_id = std::env::var("HERDR_ACTIVE_PANE_ID")
        .ok()
        .or_else(super::target::caller_pane_id);
    let response = super::send_request(&Request {
        id: "cli:terminal:new-hc".into(),
        method: Method::PaneCurrent(PaneCurrentParams { caller_pane_id }),
    })?;
    let pane = &response["result"]["pane"];
    let group = pane["pane_id"]
        .as_str()
        .and_then(crate::app::App::synced_group);
    let space = match group {
        Some((space, _)) => space,
        None => app_id("sp")?,
    };
    let tab = app_id("tb")?;
    let mut command = Command::new(crate::hc_sync::hc_binary());
    command
        .args(["run", "--bg", "--keep", "--json", "--no-parent"])
        .arg("--label")
        .arg(format!("herdr.space={space}"))
        .arg("--label")
        .arg(format!("herdr.tab={tab}"));
    if let Some(cwd) = pane["foreground_cwd"]
        .as_str()
        .or_else(|| pane["cwd"].as_str())
    {
        command.arg("--cwd").arg(cwd);
    }
    let status = command
        .arg("--")
        .arg(crate::pane::pane_shell(&config.default_shell))
        .status()?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    #[test]
    fn app_ids_have_the_desktop_shape() {
        for prefix in ["sp", "tb"] {
            let id = super::app_id(prefix).unwrap();
            assert_eq!(id.len(), 34);
            assert!(id.starts_with(prefix));
            assert!(id[2..].bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }
}
