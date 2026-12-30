use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use zbus::fdo::DBusProxy;
use zbus::names::UniqueName;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const FRONTEND: &str = "/usr/lib/xdg-desktop-portal";
const CORE: &str = "/opt/Synergy/synergy-core";

// The frontend derives both path components from the original D-Bus sender.
// Never trust a handle supplied directly to the backend by an application.
fn client_name(request: &str, session: &str) -> Option<String> {
    let request = request.strip_prefix("/org/freedesktop/portal/desktop/request/")?;
    let session = session.strip_prefix("/org/freedesktop/portal/desktop/session/")?;
    let (sender, _) = request.split_once('/')?;
    if session.split_once('/')?.0 != sender {
        return None;
    }
    let (bus, id) = sender.split_once('_')?;
    if [bus, id]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    Some(format!(":{bus}.{id}"))
}

fn matches_executable(pid: u32, expected: &str) -> std::io::Result<bool> {
    let path = Path::new(expected);
    for parent in path.ancestors() {
        let meta = fs::symlink_metadata(parent)?;
        if meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.is_symlink() {
            return Ok(false);
        }
    }
    let exe = format!("/proc/{pid}/exe");
    let running = fs::metadata(&exe)?;
    let installed = fs::metadata(path)?;
    Ok(fs::read_link(exe)? == path
        && running.dev() == installed.dev()
        && running.ino() == installed.ino())
}

async fn verified_process(bus: &DBusProxy<'_>, name: &str, expected: &str) -> anyhow::Result<bool> {
    let credentials = bus.get_connection_credentials(name.try_into()?).await?;
    let (Some(uid), Some(pid), Some(fd)) = (
        credentials.unix_user_id(),
        credentials.process_id(),
        credentials.process_fd(),
    ) else {
        return Ok(false);
    };
    if uid != fs::metadata("/proc/self")?.uid() || !matches_executable(pid, expected)? {
        return Ok(false);
    }
    if expected == CORE {
        let group = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        let service = format!(
            "0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/synergy-3.service"
        );
        if !group.lines().any(|line| line == service) {
            return Ok(false);
        }
    }
    // Check the bus-provided pidfd last. An exited process can no longer
    // match, even if another process has reused its numeric PID.
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    Ok(info.lines().any(|line| {
        line.strip_prefix("Pid:")
            .is_some_and(|v| v.trim() == pid.to_string())
    }))
}

pub(super) async fn trusted_request(
    connection: &zbus::Connection,
    sender: Option<&UniqueName<'_>>,
    request: &str,
    session: &str,
) -> anyhow::Result<bool> {
    let (Some(sender), Some(client)) = (sender, client_name(request, session)) else {
        return Ok(false);
    };
    let bus = DBusProxy::new(connection).await?;
    let owner = bus.get_name_owner(PORTAL.try_into()?).await?;
    if owner.as_str() != sender.as_str()
        || !verified_process(&bus, sender.as_str(), FRONTEND).await?
    {
        return Ok(false);
    }
    verified_process(&bus, &client, CORE).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_must_identify_the_same_unique_client() {
        let request = "/org/freedesktop/portal/desktop/request/1_538/token";
        let session = "/org/freedesktop/portal/desktop/session/1_538/other";
        assert_eq!(client_name(request, session).as_deref(), Some(":1.538"));
        assert!(client_name(request, &session.replace("538", "537")).is_none());
        assert!(client_name(session, request).is_none());
        for invalid in ["", "1_", "1_2_3", "synergy", "_2", "1_2x"] {
            assert!(
                client_name(
                    &request.replace("1_538", invalid),
                    &session.replace("1_538", invalid)
                )
                .is_none()
            );
        }
    }

    #[test]
    fn another_executable_cannot_match_synergy() {
        assert!(!matches_executable(std::process::id(), CORE).unwrap_or(false));
    }

    #[tokio::test]
    #[ignore = "requires a running portal and SYNERGY_BUS_NAME from the Synergy client"]
    async fn live_session_verifies_both_connections() -> anyhow::Result<()> {
        let connection = zbus::Connection::session().await?;
        let bus = DBusProxy::new(&connection).await?;
        let portal = bus.get_name_owner(PORTAL.try_into()?).await?;
        let other = connection.unique_name().unwrap();
        let client = std::env::var("SYNERGY_BUS_NAME")?;
        let handle = |name: &str, kind: &str| {
            let id = name.trim_start_matches(':').replace('.', "_");
            format!("/org/freedesktop/portal/desktop/{kind}/{id}/test")
        };
        let request = handle(&client, "request");
        let session = handle(&client, "session");
        assert!(trusted_request(&connection, Some(&portal), &request, &session).await?);
        assert!(!trusted_request(&connection, Some(other), &request, &session).await?);
        assert!(
            !trusted_request(
                &connection,
                Some(&portal),
                &handle(other.as_str(), "request"),
                &handle(other.as_str(), "session")
            )
            .await?
        );
        Ok(())
    }
}
