use futures_util::StreamExt;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Notify;
use zbus::message::Header;
use zbus::zvariant::OwnedValue;
use zbus::{connection, interface, Connection, DBusError, MatchRule, MessageStream};

const BUS_NAME: &str = "io.github.lymeeee.Gts9wifiFingerprintUI";
const OBJECT_PATH: &str = "/io/github/lymeeee/Gts9wifiFingerprintUI";

const UI_RUN_DIR: &str = "/run/gts9wifi-fingerprint-ui";
const READY_LEASE: &str = "/run/gts9wifi-fingerprint-ui/ready";
const PRESENTED_LEASE: &str = "/run/gts9wifi-fingerprint-ui/presented";
const CANCEL_LEASE: &str = "/run/gts9wifi-fingerprint-ui/cancel";
const LIGHT_REQUEST: &str = "/run/gts9wifi-fingerprint/light";
const ACTIVE_LEASE: &str = "/run/gts9wifi-fingerprint/active";

const TTL_US: u64 = 2_000_000;
const PRESENTED_TTL_US: u64 = 1_000_000;
const ACTIVE_MAX_TTL_US: u64 = 3_100_000;

fn monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000 + (ts.tv_nsec as u64) / 1_000
}

fn write_lease(path: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("new");
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    if unsafe { libc::fchmod(f.as_raw_fd(), 0o644) } != 0 {
        let err = io::Error::last_os_error();
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn unlink_quiet(path: &Path) {
    let _ = fs::remove_file(path);
}

pub fn authorized(
    uid: u32,
    requested: &str,
    active_id: &str,
    active: bool,
    remote: bool,
    sess_type: &str,
    sess_class: &str,
    seat: &str,
    sess_uid: Option<u32>,
) -> bool {
    !requested.is_empty()
        && requested == active_id
        && active
        && !remote
        && matches!(sess_type, "wayland" | "x11")
        && matches!(sess_class, "user" | "greeter")
        && seat == "seat0"
        && sess_uid == Some(uid)
}

pub fn light_request_matches(text: &str, token: u64, now_us: u64) -> bool {
    let expected = format!("prepare {token}\n");
    text == expected && token > 0 && token <= now_us && now_us < token.saturating_add(PRESENTED_TTL_US)
}

pub fn active_lease_valid(text: &str, now_us: u64) -> bool {
    let mut parts = text.split_whitespace();
    if parts.next() != Some("active") {
        return false;
    }
    let Some(exp_str) = parts.next() else {
        return false;
    };
    let Ok(exp) = exp_str.parse::<u64>() else {
        return false;
    };
    exp > now_us && exp - now_us <= ACTIVE_MAX_TTL_US
}

#[derive(DBusError, Debug)]
#[zbus(prefix = "io.github.lymeeee.Gts9wifiFingerprintUI")]
enum BrokerError {
    NotActiveSession(String),
    NoLease(String),
}

#[derive(Clone, Debug)]
struct LeaseClient {
    sender: String,
    uid: u32,
    session: String,
    expires_us: u64,
}

struct BrokerState {
    client: Option<LeaseClient>,
    ready_path: PathBuf,
    presented_path: PathBuf,
    cancel_path: PathBuf,
    light_path: PathBuf,
    active_path: PathBuf,
}

impl BrokerState {
    fn new() -> Self {
        Self {
            client: None,
            ready_path: PathBuf::from(READY_LEASE),
            presented_path: PathBuf::from(PRESENTED_LEASE),
            cancel_path: PathBuf::from(CANCEL_LEASE),
            light_path: PathBuf::from(LIGHT_REQUEST),
            active_path: PathBuf::from(ACTIVE_LEASE),
        }
    }

    fn clear(&mut self) {
        self.client = None;
        unlink_quiet(&self.ready_path);
        unlink_quiet(&self.presented_path);
    }

    fn next_deadline_ms(&self, now_us: u64) -> Option<u64> {
        let c = self.client.as_ref()?;
        if now_us >= c.expires_us {
            Some(0)
        } else {
            Some(((c.expires_us - now_us) + 999) / 1000)
        }
    }
}

struct Broker {
    conn: Connection,
    state: Arc<Mutex<BrokerState>>,
    deadline_notify: Arc<Notify>,
}

impl Broker {
    async fn sender_uid(&self, sender: &str) -> Result<u32, BrokerError> {
        let reply = self
            .conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixUser",
                &(sender,),
            )
            .await
            .map_err(|_| BrokerError::NotActiveSession("Not the active local session".into()))?;
        reply
            .body()
            .deserialize()
            .map_err(|_| BrokerError::NotActiveSession("Not the active local session".into()))
    }

    async fn check_active_session(&self, uid: u32, requested: &str) -> bool {
        let Ok(seat_reply) = self
            .conn
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1/seat/seat0",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.login1.Seat", "ActiveSession"),
            )
            .await
        else {
            return false;
        };
        let Ok(val) = seat_reply.body().deserialize::<OwnedValue>() else {
            return false;
        };
        let Ok((active_id, sess_path)) =
            <(String, zbus::zvariant::OwnedObjectPath)>::try_from(val)
        else {
            return false;
        };
        if active_id.is_empty() || active_id != requested {
            return false;
        }
        let Ok(sess_reply) = self
            .conn
            .call_method(
                Some("org.freedesktop.login1"),
                sess_path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.freedesktop.login1.Session",),
            )
            .await
        else {
            return false;
        };
        let Ok(props) = sess_reply
            .body()
            .deserialize::<HashMap<String, OwnedValue>>()
        else {
            return false;
        };

        let active = props
            .get("Active")
            .and_then(|v| bool::try_from(v.clone()).ok())
            .unwrap_or(false);
        let remote = props
            .get("Remote")
            .and_then(|v| bool::try_from(v.clone()).ok())
            .unwrap_or(true);
        let sess_type = props
            .get("Type")
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_default();
        let sess_class = props
            .get("Class")
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_default();
        let seat_id = props
            .get("Seat")
            .and_then(|v| <(String, zbus::zvariant::OwnedObjectPath)>::try_from(v.clone()).ok())
            .map(|(s, _)| s)
            .unwrap_or_default();
        let sess_uid = props
            .get("User")
            .and_then(|v| <(u32, zbus::zvariant::OwnedObjectPath)>::try_from(v.clone()).ok())
            .map(|(u, _)| u);

        authorized(
            uid,
            requested,
            &active_id,
            active,
            remote,
            &sess_type,
            &sess_class,
            &seat_id,
            sess_uid,
        )
    }

    async fn validate_caller(&self, hdr: &Header<'_>, session: &str) -> Result<(String, u32), BrokerError> {
        let sender = hdr
            .sender()
            .map(|s| s.to_string())
            .ok_or_else(|| BrokerError::NotActiveSession("Not the active local session".into()))?;
        let uid = self.sender_uid(&sender).await?;
        if !self.check_active_session(uid, session).await {
            return Err(BrokerError::NotActiveSession(
                "Not the active local session".into(),
            ));
        }
        Ok((sender, uid))
    }
}

#[interface(name = "io.github.lymeeee.Gts9wifiFingerprintUI")]
impl Broker {
    async fn pulse(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session: &str,
        available: bool,
    ) -> Result<(), BrokerError> {
        let (sender, uid) = self.validate_caller(&hdr, session).await?;
        let now = monotonic_us();
        let expires = now + TTL_US;
        {
            let mut st = self.state.lock().unwrap();
            let text = if available {
                format!("ready {expires}\n")
            } else {
                format!("blocked {expires}\n")
            };
            let _ = write_lease(&st.ready_path, &text);
            if !available {
                unlink_quiet(&st.presented_path);
            }
            st.client = Some(LeaseClient {
                sender,
                uid,
                session: session.to_string(),
                expires_us: expires,
            });
        }
        self.deadline_notify.notify_one();
        Ok(())
    }

    async fn presented(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session: &str,
        token: u64,
    ) -> Result<(), BrokerError> {
        let (sender, uid) = self.validate_caller(&hdr, session).await?;
        let now = monotonic_us();
        let st = self.state.lock().unwrap();
        let Some(ref c) = st.client else {
            return Err(BrokerError::NoLease("No current availability lease".into()));
        };
        if c.sender != sender || c.uid != uid || c.session != session {
            return Err(BrokerError::NoLease("No current availability lease".into()));
        }
        if now >= c.expires_us {
            return Ok(());
        }
        let ready = fs::read_to_string(&st.ready_path).unwrap_or_default();
        if !ready.starts_with("ready ") {
            return Ok(());
        }
        let light = fs::read_to_string(&st.light_path).unwrap_or_default();
        if !light_request_matches(&light, token, now) {
            return Ok(());
        }
        let _ = write_lease(&st.presented_path, &format!("ready {}\n", token + PRESENTED_TTL_US));
        Ok(())
    }

    async fn cancel(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session: &str,
    ) -> Result<(), BrokerError> {
        let (sender, uid) = self.validate_caller(&hdr, session).await?;
        let now = monotonic_us();
        let st = self.state.lock().unwrap();
        let Some(ref c) = st.client else {
            return Err(BrokerError::NoLease("No current availability lease".into()));
        };
        if c.sender != sender || c.uid != uid || c.session != session {
            return Err(BrokerError::NoLease("No current availability lease".into()));
        }
        let active = fs::read_to_string(&st.active_path).unwrap_or_default();
        if !active_lease_valid(&active, now) {
            return Ok(());
        }
        let _ = write_lease(&st.cancel_path, &format!("cancel {now}\n"));
        unlink_quiet(&st.ready_path);
        unlink_quiet(&st.presented_path);
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let _ = fs::create_dir_all(UI_RUN_DIR);
    let state = Arc::new(Mutex::new(BrokerState::new()));
    let deadline_notify = Arc::new(Notify::new());

    let conn = connection::Builder::system()
        .expect("system bus builder")
        .name(BUS_NAME)
        .expect("bus name")
        .build()
        .await
        .expect("system bus connect");

    let broker = Broker {
        conn: conn.clone(),
        state: state.clone(),
        deadline_notify: deadline_notify.clone(),
    };
    conn.object_server()
        .at(OBJECT_PATH, broker)
        .await
        .expect("export broker object");

    // Exact one-shot lease expiration timer (ZERO 250ms polling!).
    let st_timer = state.clone();
    let notify_timer = deadline_notify.clone();
    tokio::spawn(async move {
        loop {
            let wait_ms = {
                let mut st = st_timer.lock().unwrap();
                let now = monotonic_us();
                match st.next_deadline_ms(now) {
                    Some(0) => {
                        st.clear();
                        None
                    }
                    other => other,
                }
            };
            match wait_ms {
                Some(ms) => {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(ms.max(1))) => {}
                        _ = notify_timer.notified() => {}
                    }
                }
                None => {
                    notify_timer.notified().await;
                }
            }
        }
    });

    // Subscribe to D-Bus NameOwnerChanged & login1 SessionRemoved with proper AddMatch rules.
    let qcap = NonZeroUsize::new(64).unwrap();
    if let Some(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .ok()
        .and_then(|b| b.interface("org.freedesktop.DBus").ok())
        .and_then(|b| b.member("NameOwnerChanged").ok())
        .map(|b| b.build())
    {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, Some(qcap)).await {
            let st_noc = state.clone();
            let notify_noc = deadline_notify.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    if let Ok((name, _old, new_owner)) =
                        msg.body().deserialize::<(String, String, String)>()
                    {
                        let mut st = st_noc.lock().unwrap();
                        let clear = name == "org.freedesktop.login1" && new_owner.is_empty()
                            || st
                                .client
                                .as_ref()
                                .map(|c| c.sender == name && new_owner.is_empty())
                                .unwrap_or(false);
                        if clear {
                            st.clear();
                            notify_noc.notify_one();
                        }
                    }
                }
            });
        }
    }

    if let Some(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")
        .ok()
        .and_then(|b| b.interface("org.freedesktop.login1.Manager").ok())
        .and_then(|b| b.member("SessionRemoved").ok())
        .and_then(|b| b.path("/org/freedesktop/login1").ok())
        .map(|b| b.build())
    {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, Some(qcap)).await {
            let st_sr = state.clone();
            let notify_sr = deadline_notify.clone();
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    if let Ok((sid, _path)) =
                        msg.body().deserialize::<(String, zbus::zvariant::OwnedObjectPath)>()
                    {
                        let mut st = st_sr.lock().unwrap();
                        if st.client.as_ref().map(|c| c.session == sid).unwrap_or(false) {
                            st.clear();
                            notify_sr.notify_one();
                        }
                    }
                }
            });
        }
    }

    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sigint = signal(SignalKind::interrupt()).ok();
    tokio::select! {
        _ = async {
            match sigterm.as_mut() {
                Some(s) => s.recv().await,
                None => std::future::pending().await,
            }
        } => {}
        _ = async {
            match sigint.as_mut() {
                Some(s) => s.recv().await,
                None => std::future::pending().await,
            }
        } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_and_lease_checks() {
        assert!(authorized(1000, "c1", "c1", true, false, "wayland", "user", "seat0", Some(1000)));
        assert!(!authorized(1000, "c1", "c2", true, false, "wayland", "user", "seat0", Some(1000)));
        assert!(!authorized(1000, "c1", "c1", false, false, "wayland", "user", "seat0", Some(1000)));
        assert!(!authorized(1000, "c1", "c1", true, true, "wayland", "user", "seat0", Some(1000)));
        assert!(!authorized(1000, "c1", "c1", true, false, "tty", "user", "seat0", Some(1000)));
        assert!(!authorized(1000, "c1", "c1", true, false, "wayland", "user", "seat1", Some(1000)));
        assert!(!authorized(1001, "c1", "c1", true, false, "wayland", "user", "seat0", Some(1000)));

        assert!(light_request_matches("prepare 100\n", 100, 500));
        assert!(!light_request_matches("prepare 100\n", 100, 1_000_100));
        assert!(!light_request_matches("prepare 101\n", 100, 500));

        assert!(active_lease_valid("active 3000000 verify\n", 1_000_000));
        assert!(!active_lease_valid("active 5000000 verify\n", 1_000_000));
        assert!(!active_lease_valid("active 1000000 verify\n", 1_000_000));
    }
}
