//! Best-effort desktop notifications over the user session D-Bus
//! (`org.freedesktop.Notifications`).
//!
//! Gracefully no-ops on headless or non-graphical sessions where no session bus
//! or notification daemon is available.

use std::collections::HashMap;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use zbus::Variant;
use zbus::connection::Builder;

const APP_NAME: &str = "Kuiper";
const APP_ICON: &str = "utilities-terminal";
const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
const NOTIFY_DEST: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFY_IFACE: &str = "org.freedesktop.Notifications";
const ERR_NAME_HAS_NO_OWNER: &str = "org.freedesktop.DBus.Error.NameHasNoOwner";
const ERR_SERVICE_UNKNOWN: &str = "org.freedesktop.DBus.Error.ServiceUnknown";
const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub summary: String,
    pub body: String,
}

/// Build the notification shown after `kuiper preinstall` activates new packages.
pub fn preinstall_message(installed_count: usize) -> Message {
    let body = match installed_count {
        1 => "Installed 1 package. Ready to use in new terminals.".to_owned(),
        n => format!("Installed {n} packages. Ready to use in new terminals."),
    };
    Message {
        summary: "Preinstalled packages ready".to_owned(),
        body,
    }
}

/// Send a desktop notification on the user session bus if a notification daemon
/// is currently running. Returns `Ok(true)` if delivered, `Ok(false)` if no
/// notification daemon owns `org.freedesktop.Notifications`, or `Err` if the
/// bus/call failed or timed out.
pub fn try_send(msg: &Message) -> Result<bool, String> {
    try_send_to(None, msg, TIMEOUT)
}

fn try_send_to(address: Option<&str>, msg: &Message, timeout: Duration) -> Result<bool, String> {
    let address = address.map(ToOwned::to_owned);
    let msg = msg.clone();
    let (tx, rx) = mpsc::channel();
    let _worker = thread::spawn(move || {
        let result = send_blocking(address.as_deref(), &msg, timeout);
        let _ = tx.send(result);
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(mpsc::RecvTimeoutError::Timeout) => Err("session bus timed out".to_owned()),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("notification worker disconnected".to_owned())
        }
    }
}

fn send_blocking(
    address: Option<&str>,
    msg: &Message,
    timeout: Duration,
) -> Result<bool, zbus::Error> {
    zbus::block_on(async {
        let builder = match address {
            Some(addr) => Builder::address(addr),
            None => Builder::session(),
        };
        let conn = builder.method_timeout(timeout).build().await?;

        // Resolve the current unique bus name instead of calling the well-known
        // name directly: unique names (:x.y) cannot trigger D-Bus activation if
        // the notification daemon is absent or exits between calls.
        let owner: String = match conn
            .call_method(
                Some(DBUS_DEST),
                DBUS_PATH,
                Some(DBUS_IFACE),
                "GetNameOwner",
                &(NOTIFY_DEST,),
            )
            .await
        {
            Ok(reply) => reply.body().deserialize()?,
            Err(e) if is_missing_owner_error(&e) => return Ok(false),
            Err(e) => return Err(e),
        };

        let actions: Vec<&str> = Vec::new();
        let hints: HashMap<&str, Variant<'_>> = HashMap::new();
        match conn
            .call_method(
                Some(owner.as_str()),
                NOTIFY_PATH,
                Some(NOTIFY_IFACE),
                "Notify",
                &(
                    APP_NAME,
                    0u32,
                    APP_ICON,
                    msg.summary.as_str(),
                    msg.body.as_str(),
                    actions,
                    hints,
                    -1i32,
                ),
            )
            .await
        {
            Ok(reply) => {
                let _id: u32 = reply.body().deserialize()?;
                Ok(true)
            }
            Err(e) if is_missing_owner_error(&e) => Ok(false),
            Err(e) => Err(e),
        }
    })
}

fn is_missing_owner_error(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if matches!(name.as_str(), ERR_NAME_HAS_NO_OWNER | ERR_SERVICE_UNKNOWN)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    #[test]
    fn formats_singular_and_plural_preinstall_messages() {
        assert_eq!(
            preinstall_message(1),
            Message {
                summary: "Preinstalled packages ready".into(),
                body: "Installed 1 package. Ready to use in new terminals.".into(),
            }
        );
        assert_eq!(
            preinstall_message(4),
            Message {
                summary: "Preinstalled packages ready".into(),
                body: "Installed 4 packages. Ready to use in new terminals.".into(),
            }
        );
    }

    #[test]
    fn unreachable_session_bus_returns_error_without_panicking() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("no-such-bus");
        let addr = format!("unix:path={}", missing.display());
        let res = try_send_to(Some(&addr), &preinstall_message(2), TIMEOUT);
        assert!(res.is_err());
        Ok(())
    }

    #[test]
    fn stalled_session_bus_times_out_promptly() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let socket = dir.path().join("stalled-bus");
        let listener = UnixListener::bind(&socket)?;
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = done_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        let addr = format!("unix:path={}", socket.display());
        let started = Instant::now();
        let res = try_send_to(
            Some(&addr),
            &preinstall_message(1),
            Duration::from_millis(150),
        );
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        let _ = server.join();

        assert!(res.is_err(), "expected timeout error, got {res:?}");
        assert!(
            elapsed < Duration::from_secs(1),
            "stalled bus took too long: {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn missing_owner_errors_are_recognized() -> Result<(), zbus::Error> {
        let method_error = |name: &str| -> Result<zbus::Error, zbus::Error> {
            Ok(zbus::Error::MethodError(
                zbus::names::OwnedErrorName::try_from(name)?,
                None,
                zbus::Message::method_call("/", "Ping").build(&())?,
            ))
        };
        assert!(is_missing_owner_error(&method_error(
            ERR_NAME_HAS_NO_OWNER
        )?));
        assert!(is_missing_owner_error(&method_error(ERR_SERVICE_UNKNOWN)?));
        assert!(!is_missing_owner_error(&method_error(
            "org.freedesktop.DBus.Error.AccessDenied"
        )?));
        Ok(())
    }
}
