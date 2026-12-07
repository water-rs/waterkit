//! Authorizing a control client through polkit
//! (`org.freedesktop.PolicyKit1.Authority.CheckAuthorization`).

use std::collections::HashMap;

use zbus::{OwnedVariant, Variant};

#[zbus::proxy(
    interface = "org.freedesktop.PolicyKit1.Authority",
    default_service = "org.freedesktop.PolicyKit1",
    default_path = "/org/freedesktop/PolicyKit1/Authority"
)]
trait Authority {
    #[allow(clippy::type_complexity)]
    fn check_authorization(
        &self,
        subject: &(&str, HashMap<&str, Variant<'_>>),
        action_id: &str,
        details: HashMap<&str, &str>,
        flags: u32,
        cancellation_id: &str,
    ) -> zbus::Result<(bool, bool, HashMap<String, OwnedVariant>)>;
}

/// `AllowUserInteraction`: polkit may ask the user to authenticate.
const ALLOW_USER_INTERACTION: u32 = 1;

/// The process start time polkit's `unix-process` subject takes: field 22
/// of `/proc/<pid>/stat` (`proc(5)`), counted after the parenthesised
/// command name, which may itself contain spaces.
fn start_time(pid: i32) -> std::io::Result<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let after_name = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest)
        .ok_or_else(|| std::io::Error::other("malformed /proc/<pid>/stat"))?;
    // `after_name` starts at field 3, so field 22 is its 20th.
    after_name
        .split_whitespace()
        .nth(19)
        .and_then(|field| field.parse().ok())
        .ok_or_else(|| std::io::Error::other("malformed /proc/<pid>/stat"))
}

/// Whether the process `pid` of user `uid` may use `action`.
pub(crate) async fn authorized(
    bus: &zbus::Connection,
    action: &str,
    pid: i32,
    uid: u32,
) -> Result<bool, String> {
    let authority = AuthorityProxy::new(bus)
        .await
        .map_err(|error| error.to_string())?;
    let start_time = start_time(pid).map_err(|error| error.to_string())?;
    let subject = (
        "unix-process",
        HashMap::from([
            (
                "pid",
                Variant::from(u32::try_from(pid).map_err(|error| error.to_string())?),
            ),
            ("start-time", Variant::from(start_time)),
            (
                "uid",
                Variant::from(i32::try_from(uid).map_err(|error| error.to_string())?),
            ),
        ]),
    );
    let (allowed, _challenge, _details) = authority
        .check_authorization(&subject, action, HashMap::new(), ALLOW_USER_INTERACTION, "")
        .await
        .map_err(|error| error.to_string())?;
    Ok(allowed)
}
