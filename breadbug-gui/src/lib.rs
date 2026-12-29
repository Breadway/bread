//! The breadbug window: pick an app, say what happened, read exactly what a
//! report contains, then save it, send it, or cancel.
//!
//! All behaviour that matters (what is built, what is sent, when sending is
//! refused) lives in `breadbug::session`, which the CLI shares, so this file
//! is only wiring. The layout is in `ui/`. Slow work (building a report runs
//! helper commands; sending touches the network) runs off the UI thread.

pub mod launch;
pub mod look;
pub mod preview;
pub mod text;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use bread_bug::consent::{self, CONSENT_TEXT};
use bread_bug::report::{AppEntry, Prepared};
use breadbug::session::{self, SendOutcome};
use breadbug::Env;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};

slint::include_modules!();

/// Asks where to save a report, given a suggested file name. May block.
pub type PickPath = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// The desktop's file chooser.
pub fn system_picker() -> PickPath {
    Arc::new(|name| {
        rfd::FileDialog::new()
            .set_title("Save the report")
            .set_file_name(name)
            .save_file()
    })
}

struct State {
    env: Env,
    apps: Vec<AppEntry>,
    app: Option<String>,
    live_pid: Option<u32>,
    prepared: Option<Prepared>,
    /// Counts builds, so that one that was abandoned is ignored.
    build: u64,
}

type Shared = Arc<Mutex<State>>;

fn lock(state: &Shared) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn enter_details(window: &Reporter, state: &Shared, app: &str) {
    let mut st = lock(state);
    st.app = Some(app.to_string());
    st.live_pid = session::live_stack_pid(&st.env, app);
    window.set_details_title(format!("What went wrong with {}?", text::app_name(app)).into());
    window.set_kind(text::index_of_type(session::default_type(&st.env, app)));
    window.set_notes(SharedString::new());
    window.set_live(false);
    window.set_live_available(st.live_pid.is_some());
    window.set_page("details".into());
}

/// Empty the preview, so that nothing from an earlier build can be read,
/// saved or sent.
fn clear_preview(window: &Reporter, state: &mut State) {
    preview::rebuild_started(&mut state.prepared);
    window.set_can_save(false);
    window.set_can_send(false);
    window.set_full_report(false);
    window.set_summary(SharedString::new());
    window.set_status(SharedString::new());
    window.set_redactions(SharedString::new());
    window.set_own_notes(SharedString::new());
    window.set_system(SharedString::new());
    window.set_sha(SharedString::new());
    window.set_metrics(model(Vec::new()));
    window.set_report(model(Vec::new()));
}

fn show_report(window: &Reporter, prepared: &Prepared) {
    let report = &prepared.report;
    let name = text::app_name(&report.app.id);
    window.set_summary(
        format!(
            "{name} · {} report · {:.1} KiB",
            report.report_type.as_str(),
            prepared.bytes.len() as f64 / 1024.0,
        )
        .into(),
    );
    let metric = |value: usize, title: &str| Metric {
        value: i32::try_from(value).unwrap_or(i32::MAX),
        title: title.into(),
    };
    window.set_metrics(model(vec![
        metric(report.logs.len() + report.daemon_logs.len(), "Log lines"),
        metric(report.markers.len(), "Crash records"),
        metric(report.events.len(), "Events"),
        metric(report.journal.len(), "Journal lines"),
    ]));
    window.set_redactions(
        format!(
            "{} Nothing has been sent.",
            text::redaction_summary(&report.redactions)
        )
        .into(),
    );
    window.set_own_notes(report.notes.clone().unwrap_or_default().into());
    window.set_system(
        format!(
            "App: {name} {}\nSystem: {} · {}\nKernel: {}\nAlso includes installed app versions, runtime status and any stack trace you agreed to.",
            report.app.version.as_deref().unwrap_or("(version unknown)"),
            report.system.os_id.as_deref().unwrap_or("unknown"),
            report.system.arch,
            report.system.kernel.as_deref().unwrap_or("unknown"),
        )
        .into(),
    );
    let exact = String::from_utf8_lossy(&prepared.bytes);
    window.set_report(model(
        preview::chunks(&exact)
            .into_iter()
            .map(SharedString::from)
            .collect(),
    ));
    window.set_sha(prepared.sha256.as_str().into());
}

fn finish_build(window: &Reporter, state: &Shared, build: u64, built: Result<Prepared, String>) {
    let mut st = lock(state);
    if st.build != build {
        return;
    }
    window.set_preparing(false);
    match built {
        Ok(prepared) => {
            let enabled = session::upload_enabled(&st.env).unwrap_or(false);
            show_report(window, &prepared);
            window.set_status(if enabled {
                "Send uploads exactly this report. You will get a receipt you can use to delete it."
                    .into()
            } else {
                text::SENDING_OFF_HINT.into()
            });
            let ready = preview::settle(&mut st.prepared, Ok::<_, String>(prepared));
            let (save, send) = preview::actions(ready, enabled);
            window.set_can_save(save);
            window.set_can_send(send);
        }
        Err(e) => {
            preview::settle(&mut st.prepared, Err::<Prepared, _>(()));
            window.set_summary("The report could not be prepared. Go back to try again.".into());
            window.set_status(format!("Could not build the report: {e}").into());
        }
    }
    window.set_page("preview".into());
}

fn done(window: &Reporter, title: &str, body: String) {
    window.set_done_title(title.into());
    window.set_done_body(body.into());
    window.set_page("done".into());
}

fn sent(res: Result<SendOutcome, String>) -> (&'static str, String) {
    match res {
        Ok(SendOutcome::Sent { receipt, deletable }) => (
            "Sent, thank you",
            format!(
                "Your receipt: {receipt}\n{}",
                if deletable {
                    "You can delete the report later from Settings, Privacy & security, Bug reports, or with `breadbug delete`."
                } else {
                    "This report was already on the server."
                }
            ),
        ),
        Ok(SendOutcome::Queued { why }) => (
            "Saved to send later",
            format!("The server could not be reached ({why}). The report is queued and will be retried. You can see or drop it in Settings."),
        ),
        Ok(SendOutcome::QueueFull { why }) => (
            "Not sent",
            format!("The server could not be reached ({why}) and the queue is full. Run the reporter again and save the report to a file instead."),
        ),
        Ok(SendOutcome::Rejected { why }) => (
            "The server refused the report",
            format!("{why}. Nothing more will be tried. Run the reporter again to save it to a file."),
        ),
        Ok(SendOutcome::Disabled) => ("Sending is turned off", text::SENDING_OFF_HINT.to_string()),
        Err(e) => ("Could not send", e),
    }
}

/// Run `work` on its own thread and hand its result to the window.
fn in_background<T: Send + 'static>(
    window: Weak<Reporter>,
    work: impl FnOnce() -> T + Send + 'static,
    then: impl FnOnce(&Reporter, T) + Send + 'static,
) {
    std::thread::spawn(move || {
        // A panic must still answer, or the button would stay busy.
        let result = work();
        let _ = window.upgrade_in_event_loop(move |w| then(&w, result));
    });
}

fn guarded<T>(work: impl FnOnce() -> Result<T, String>, failed: &str) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(failed.to_string()))
}

fn close(window: &Weak<Reporter>) {
    if let Some(window) = window.upgrade() {
        let _ = window.hide();
    }
}

/// Make the window, filled in and wired up. It is not shown yet.
pub fn build_window(
    env: Env,
    preselect: Option<String>,
    pick_path: PickPath,
) -> Result<Reporter, slint::PlatformError> {
    let window = Reporter::new()?;
    let apps = session::apps(&env);
    let first_run = !consent::seen(&env.state_dir);
    let preselected = preselect.filter(|p| apps.iter().any(|e| &e.app == p));

    let now = now_ms();
    window.set_apps(model(
        apps.iter()
            .map(|e| App {
                name: text::app_name(&e.app).into(),
                icon: text::app_icon(&e.app).into(),
                problem: text::app_problem(e, now).into(),
                version: e.version.as_deref().unwrap_or("Version unknown").into(),
            })
            .collect(),
    ));
    window.set_consent_text(CONSENT_TEXT.into());
    window.set_kinds(model(text::TYPE_LABELS.iter().map(|&s| s.into()).collect()));

    let state: Shared = Arc::new(Mutex::new(State {
        env,
        apps,
        app: None,
        live_pid: None,
        prepared: None,
        build: 0,
    }));

    let weak = window.as_weak();
    window.on_quit(move || close(&weak));

    let (weak, shared, after) = (window.as_weak(), state.clone(), preselected.clone());
    window.on_accept_consent(move || {
        let Some(window) = weak.upgrade() else { return };
        consent::mark_seen(&lock(&shared).env.state_dir);
        match &after {
            Some(app) => enter_details(&window, &shared, app),
            None => window.set_page("pick".into()),
        }
    });

    let (weak, shared) = (window.as_weak(), state.clone());
    window.on_next(move || {
        let Some(window) = weak.upgrade() else { return };
        let app = usize::try_from(window.get_selected())
            .ok()
            .and_then(|i| lock(&shared).apps.get(i).map(|e| e.app.clone()));
        if let Some(app) = app {
            enter_details(&window, &shared, &app);
        }
    });

    let (weak, shared) = (window.as_weak(), state.clone());
    window.on_back(move || {
        let Some(window) = weak.upgrade() else { return };
        match window.get_page().as_str() {
            "details" => {
                lock(&shared).build += 1;
                window.set_preparing(false);
                window.set_page("pick".into());
            }
            "preview" => window.set_page("details".into()),
            _ => {}
        }
    });

    let (weak, shared) = (window.as_weak(), state.clone());
    window.on_preview(move || {
        let Some(window) = weak.upgrade() else { return };
        let mut st = lock(&shared);
        let Some(app) = st.app.clone() else { return };
        clear_preview(&window, &mut st);
        st.build += 1;
        let build = st.build;
        let env = st.env.clone();
        let kind = text::type_from_index(window.get_kind());
        let notes = window.get_notes().to_string();
        let live_pid = st.live_pid.filter(|_| window.get_live());
        drop(st);
        window.set_preparing(true);
        let shared = shared.clone();
        in_background(
            weak.clone(),
            move || {
                guarded(
                    || {
                        session::build_report(&env, &app, kind, Some(notes), live_pid)
                            .map_err(|e| format!("{e:#}"))
                    },
                    "building the report failed unexpectedly",
                )
            },
            move |window, built| finish_build(window, &shared, build, built),
        );
    });

    let (weak, shared) = (window.as_weak(), state.clone());
    window.on_save(move || {
        let Some(window) = weak.upgrade() else { return };
        let (env, prepared) = {
            let st = lock(&shared);
            (st.env.clone(), st.prepared.clone())
        };
        let Some(p) = prepared else { return };
        window.set_saving(true);
        let pick = pick_path.clone();
        in_background(
            weak.clone(),
            move || {
                let name = format!(
                    "breadbug-{}-{}.json",
                    p.report.app.id, p.report.created_unix
                );
                let path = pick(&name)?;
                let saved = session::save(&env, &p, &path).map_err(|e| format!("{e:#}"));
                Some(saved.map(|()| path))
            },
            |window, saved| {
                window.set_saving(false);
                match saved {
                    Some(Ok(path)) => done(
                        window,
                        "Saved",
                        format!(
                            "The report was saved to {}.\nNothing was sent.",
                            path.display()
                        ),
                    ),
                    Some(Err(e)) => done(window, "Could not save", e),
                    // The chooser was closed.
                    None => {}
                }
            },
        );
    });

    let (weak, shared) = (window.as_weak(), state.clone());
    window.on_send(move || {
        let Some(window) = weak.upgrade() else { return };
        let (env, prepared) = {
            let st = lock(&shared);
            (st.env.clone(), st.prepared.clone())
        };
        let Some(p) = prepared else { return };
        window.set_sending(true);
        in_background(
            weak.clone(),
            move || {
                guarded(
                    || session::send(&env, &p).map_err(|e| format!("{e:#}")),
                    "Sending failed unexpectedly.",
                )
            },
            |window, res| {
                window.set_sending(false);
                let (title, body) = sent(res);
                done(window, title, body);
            },
        );
    });

    // An app named on the command line skips the picker, and still waits
    // behind the one-time notice on a first run.
    if first_run {
        window.set_page("consent".into());
    } else if let Some(app) = &preselected {
        enter_details(&window, &state, app);
    } else {
        window.set_page("pick".into());
    }

    Ok(window)
}
