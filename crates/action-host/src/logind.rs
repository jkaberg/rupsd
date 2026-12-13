//! The logind seam. The real implementation is compiled but never run
//! in tests; they use fakes.

const DEST: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const IFACE: &str = "org.freedesktop.login1.Manager";

/// Answer to `CanPowerOff`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogindAnswer {
    Yes,
    No,
    Challenge,
    Na,
    Inhibited,
    /// The call itself failed (bus gone, access denied).
    Error(String),
}

impl LogindAnswer {
    /// Map logind's reply string; an unknown word is an error.
    pub fn parse(s: &str) -> Self {
        match s {
            "yes" => Self::Yes,
            "no" => Self::No,
            "challenge" => Self::Challenge,
            "na" => Self::Na,
            "inhibited" => Self::Inhibited,
            other => Self::Error(format!("unexpected CanPowerOff reply {other:?}")),
        }
    }
}

/// `org.freedesktop.login1.Manager`, the two calls rupsd needs.
pub trait Logind: Send + Sync + 'static {
    fn can_power_off(&self) -> impl Future<Output = LogindAnswer> + Send;
    /// `PowerOff(interactive = false)`.
    fn power_off(&self) -> impl Future<Output = Result<(), String>> + Send;
}

/// Real logind on the system bus. Connects per call, so a restarted bus
/// does not leave a dead connection behind.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZbusLogind;

impl Logind for ZbusLogind {
    async fn can_power_off(&self) -> LogindAnswer {
        let call = async {
            let conn = crate::bus::system().await?;
            let reply = conn
                .call_method(Some(DEST), PATH, Some(IFACE), "CanPowerOff", &())
                .await?;
            reply.body().deserialize::<String>()
        };
        match call.await {
            Ok(s) => LogindAnswer::parse(&s),
            Err(e) => LogindAnswer::Error(e.to_string()),
        }
    }

    async fn power_off(&self) -> Result<(), String> {
        let conn = crate::bus::system().await.map_err(|e| e.to_string())?;
        conn.call_method(Some(DEST), PATH, Some(IFACE), "PowerOff", &(false,))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}
