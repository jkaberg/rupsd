//! `rupsd hook scaffold <name>`: the three files a `unit` hook needs,
//! printed with where each goes. It writes nothing.
use std::path::Path;
use std::time::Duration;

use rupsd_model::settings::UserConfig;
use serde_json::Value;

use crate::daemon::hooks::{self, HookDef};

/// How much shorter than the hook `timeout` the unit's own timeouts are,
/// so systemd ends the job before the daemon gives up on it.
const MARGIN: Duration = Duration::from_secs(2);

/// What the scaffold is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub hook: String,
    pub unit: String,
    pub timeout: Duration,
    pub trigger: String,
    /// The user the daemon runs as: the subject of the polkit rule.
    pub user: String,
}

/// The arguments of `rupsd hook scaffold`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Args {
    pub name: String,
    pub config: Option<String>,
    pub unit: Option<String>,
    pub timeout: Option<String>,
    pub user: Option<String>,
}

/// The hook as `rupsd.yaml` has it, if it does.
fn from_config(path: &Path, name: &str) -> Result<Option<HookDef>, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let cfg = UserConfig::from_yaml(&text, &path.display().to_string())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let defs = hooks::parse(&cfg.hooks).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(defs.into_iter().find(|d| d.name == name))
}

/// A plain user name, `^[a-z_][a-z0-9_-]{0,31}$`: nothing that could
/// leave the string it is put in.
pub fn valid_user(u: &str) -> bool {
    let mut b = u.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_lowercase() || c == b'_')
        && u.len() <= 32
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// The spec from the config when the hook is there, else from the flags.
pub fn spec(a: &Args) -> Result<Spec, String> {
    if !hooks::valid_name(&a.name) {
        return Err(format!(
            "{:?} is not a hook name: 1-32 characters of a-z, 0-9, _ and -",
            a.name
        ));
    }
    let user = a.user.clone().unwrap_or_else(|| "rupsd".to_owned());
    // Both go into the polkit rule, which is JavaScript.
    if !valid_user(&user) {
        return Err(format!(
            "{user:?} is not a user name: [a-z_] then up to 31 of [a-z0-9_-]"
        ));
    }
    let dir = a.config.as_deref().unwrap_or("/etc/rupsd");
    let file = Path::new(dir).join(crate::daemon::config::CONFIG_FILE);
    if let Some(d) = from_config(&file, &a.name)? {
        if a.unit.is_some() || a.timeout.is_some() {
            return Err(format!(
                "hook {} is in {}: its unit and timeout are read from there",
                a.name,
                file.display()
            ));
        }
        let unit = d.unit.ok_or_else(|| {
            format!(
                "hook {} in {} is not a unit hook (it has no unit:)",
                a.name,
                file.display()
            )
        })?;
        if !rupsd_action_host::valid_unit_name(&unit) {
            return Err(format!("{unit:?} is not a service name"));
        }
        return Ok(Spec {
            hook: d.name,
            unit,
            timeout: d.timeout,
            trigger: d.trigger.as_str().to_owned(),
            user,
        });
    }
    let unit = a
        .unit
        .clone()
        .unwrap_or_else(|| format!("rupsd-{}.service", a.name));
    if !rupsd_action_host::valid_unit_name(&unit) {
        return Err(format!(
            "{unit:?} is not a service name: [A-Za-z0-9:_.-]+ and .service, no template instances (@)"
        ));
    }
    let timeout = match &a.timeout {
        Some(t) => hooks::timeout_of(&a.name, &Value::String(t.clone()))?,
        None => hooks::DEFAULT_TIMEOUT,
    };
    Ok(Spec {
        hook: a.name.clone(),
        unit,
        timeout,
        trigger: "shutdown".to_owned(),
        user,
    })
}

/// The three blocks, each under the path it goes to.
pub fn render(s: &Spec) -> String {
    let Spec {
        hook,
        unit,
        timeout,
        trigger,
        user,
    } = s;
    let t = timeout.as_secs();
    let inner = timeout
        .saturating_sub(MARGIN)
        .max(Duration::from_secs(1))
        .as_secs();
    format!(
        r#"# rupsd hook {hook}: three files. Nothing has been written.

# ---- 1. /etc/systemd/system/{unit} ----
# Started by the rupsd hook {hook}. rupsd can start this unit, never stop
# it: systemd ends it on the timeouts below, which must not be above the
# hook timeout ({t}s), or the hook's check fails.
[Unit]
Description=rupsd hook {hook}

[Service]
Type=oneshot
TimeoutStartSec={inner}s
TimeoutStopSec={inner}s
# The unit runs as root unless a user is set. When the work does not
# need root, run it as a user of its own:
#User=rupsd-hooks
# What rupsd tells the hook (JSON: hook, trigger, reason, battery, ...),
# written by the daemon just before the start. The daemon's user can
# write that file, so it is untrusted data: read it as a credential, as
# here. Never use EnvironmentFile= on it: a root unit that takes its
# environment from a file the daemon's user can write hands that user
# root.
LoadCredential=context:/run/rupsd/hooks/{hook}.json
ExecStart=/usr/local/sbin/{hook} ${{CREDENTIALS_DIRECTORY}}/context

# ---- 2. /etc/polkit-1/rules.d/50-rupsd-{hook}.rules ----
// Lets the rupsd daemon (user {user}) start {unit} and nothing else:
// not stop it, not start another unit. polkit ignores rules in
// /run/polkit-1/rules.d.
polkit.addRule(function(action, subject) {{
    if (action.id == "org.freedesktop.systemd1.manage-units" &&
        action.lookup("unit") == "{unit}" &&
        action.lookup("verb") == "start" &&
        subject.user == "{user}") {{
        return polkit.Result.YES;
    }}
}});

# ---- 3. /etc/rupsd/rupsd.yaml ----
actions:
  hooks:
    {hook}:
      on: {trigger}
      unit:
        name: {unit}
      timeout: {t}s

# Then: systemctl daemon-reload; rupsd reload; rupsd hook test {hook} --yes
"#
    )
}

/// `rupsd hook scaffold`: print, or say why not.
pub fn run(a: &Args) -> Result<String, String> {
    spec(a).map(|s| render(&s))
}

#[cfg(test)]
mod tests;
