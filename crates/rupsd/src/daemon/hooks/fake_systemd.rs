//! A fake system bus for the `unit` hooks: no test ever connects to a
//! real one, and no unit is ever started.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rupsd_action_host::{BusFuture, JobRemoved, StartError, Systemd, UnitProps};
use tokio::sync::mpsc;

pub struct FakeSystemd {
    pub props: Mutex<Result<UnitProps, String>>,
    /// polkit refuses `StartUnit`.
    pub denied: Mutex<bool>,
    /// `unit_props` never answers.
    pub hang_props: Mutex<bool>,
    /// The job's result, or `None` for a job that never ends.
    pub result: Mutex<Option<&'static str>>,
    /// How long the job runs.
    pub runs: Duration,
    subs: Mutex<Vec<mpsc::UnboundedSender<JobRemoved>>>,
    /// Every call, in order: `props x`, `subscribe`, `start x`.
    pub calls: Mutex<Vec<String>>,
}

impl FakeSystemd {
    /// A loaded unit with 5 s timeouts that polkit lets start; its job ends
    /// `done` at once.
    pub fn ok() -> Arc<FakeSystemd> {
        Arc::new(FakeSystemd {
            props: Mutex::new(Ok(UnitProps {
                load_state: "loaded".into(),
                timeout_start_usec: 5_000_000,
                timeout_stop_usec: 5_000_000,
            })),
            denied: Mutex::new(false),
            hang_props: Mutex::new(false),
            result: Mutex::new(Some("done")),
            runs: Duration::ZERO,
            subs: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub fn started(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.starts_with("start "))
            .count()
    }
}

/// The fake behind the trait object the scheduler takes.
pub struct Bus(pub Arc<FakeSystemd>);

impl Systemd for Bus {
    fn job_removed(&self) -> BusFuture<'_, Result<mpsc::UnboundedReceiver<JobRemoved>, String>> {
        Box::pin(async {
            self.0.calls.lock().unwrap().push("subscribe".into());
            let (tx, rx) = mpsc::unbounded_channel();
            self.0.subs.lock().unwrap().push(tx);
            Ok(rx)
        })
    }

    fn start_unit<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<String, StartError>> {
        Box::pin(async move {
            let n = {
                let mut c = self.0.calls.lock().unwrap();
                c.push(format!("start {unit}"));
                c.len()
            };
            if *self.0.denied.lock().unwrap() {
                return Err(StartError::Denied(
                    "org.freedesktop.DBus.Error.AccessDenied: Access denied".into(),
                ));
            }
            let job = format!("/org/freedesktop/systemd1/job/{n}");
            if let Some(r) = *self.0.result.lock().unwrap() {
                let (me, job, unit) = (self.0.clone(), job.clone(), unit.to_owned());
                tokio::spawn(async move {
                    tokio::time::sleep(me.runs).await;
                    for s in me.subs.lock().unwrap().iter() {
                        let _ = s.send(JobRemoved {
                            job: job.clone(),
                            unit: unit.clone(),
                            result: r.to_owned(),
                        });
                    }
                });
            }
            Ok(job)
        })
    }

    fn unit_props<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<UnitProps, String>> {
        Box::pin(async move {
            self.0.calls.lock().unwrap().push(format!("props {unit}"));
            if *self.0.hang_props.lock().unwrap() {
                std::future::pending::<()>().await;
            }
            self.0.props.lock().unwrap().clone()
        })
    }
}
