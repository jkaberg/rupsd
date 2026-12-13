//! The system bus connection shared by logind and systemd.
//!
//! zbus's default is `/var/run/dbus/system_bus_socket`. The container
//! image is built `FROM scratch` and has no `/var/run` link, and the
//! compose file mounts the host's socket at `/run/dbus`, systemd's own
//! path: the default never connects there, so power-off and unit hooks
//! would fail in Docker (found on the test host).

use std::path::Path;

use zbus::Connection;

const RUN: &str = "/run/dbus/system_bus_socket";
const VAR_RUN: &str = "/var/run/dbus/system_bus_socket";

/// Where the system bus is: `DBUS_SYSTEM_BUS_ADDRESS` when set, else
/// `/run/dbus` when its socket exists, else `/var/run/dbus`.
fn system_bus_address(env: Option<&str>, exists: impl Fn(&Path) -> bool) -> String {
    if let Some(a) = env.map(str::trim).filter(|a| !a.is_empty()) {
        return a.to_owned();
    }
    if exists(Path::new(RUN)) {
        format!("unix:path={RUN}")
    } else {
        format!("unix:path={VAR_RUN}")
    }
}

/// A new connection to the system bus.
pub(crate) async fn system() -> zbus::Result<Connection> {
    let env = std::env::var("DBUS_SYSTEM_BUS_ADDRESS").ok();
    let addr = system_bus_address(env.as_deref(), Path::exists);
    zbus::connection::Builder::address(addr.as_str())
        .build()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_socket_comes_first_when_it_exists() {
        let a = system_bus_address(None, |p| p == Path::new(RUN));
        assert_eq!(a, "unix:path=/run/dbus/system_bus_socket");
    }

    #[test]
    fn without_it_the_var_run_socket_is_used() {
        let a = system_bus_address(None, |_| false);
        assert_eq!(a, "unix:path=/var/run/dbus/system_bus_socket");
    }

    #[test]
    fn the_environment_wins_and_a_blank_one_is_ignored() {
        let a = system_bus_address(Some("unix:path=/x/bus"), |_| true);
        assert_eq!(a, "unix:path=/x/bus");
        let a = system_bus_address(Some("  "), |p| p == Path::new(RUN));
        assert_eq!(a, "unix:path=/run/dbus/system_bus_socket");
    }
}
