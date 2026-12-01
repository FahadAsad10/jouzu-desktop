//! The runtime's latest answers about models and image providers, kept so a
//! client never waits for a list it has already been given.
//!
//! Every runtime the host starts reads the same configuration, so they register
//! the same models: the last list any of them answered (`get_available_models`)
//! is what the next one will answer too. The host keeps that answer, and the
//! model a blank runtime reported at start (`get_state`), and nothing else: it is
//! a copy of the runtime's words, never a list or default of the host's own. A
//! newer answer replaces it; a configuration change forgets it, and answers from
//! runtimes started before that change are not taken (`generation`).
//!
//! The generation is the host's configuration generation: every configuration
//! change raises it (`forget`), and AppView publishes it with each answer, so a
//! client knows whether what it shows is for the current configuration.
//!
//! The provider report (`agent/jouzu-desktop/providers.json`) is the runtime's
//! answer about providers: which exist, their names, sign-in and key support,
//! whether each is added and with what credential, and which can make images.
//! Desktop's extension writes it inside the first runtime of a generation, in
//! `session_start`, and announces it with the documented extension status
//! channel (`setStatus("jouzu-desktop-providers", "<token> …")`); the host reads
//! it then. The token is the generation the host passed when it started that
//! runtime (`report_token`); it also names this host process, so a report left
//! from an earlier start is never taken for a new one. A runtime that answered
//! without announcing one in time is a definite answer too: the facts are
//! unavailable, with the reason (`missing`).

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
};

use serde_json::{json, Value};

#[derive(Default)]
struct Known {
    models: Vec<Value>,
    /// A runtime answered `get_available_models` for this generation; an empty
    /// list is then an answer, not a wait.
    answered: bool,
    start_model: Option<Value>,
}

#[derive(Default)]
struct Report {
    /// The newest report taken, possibly from an earlier generation.
    report: Option<Value>,
    /// A runtime of this generation answered without announcing a report.
    missing: Option<(u64, String)>,
}

pub struct KnownModels {
    known: Mutex<Known>,
    report: Mutex<Report>,
    generation: AtomicU64,
    /// Names this host process in the report's token.
    boot: u64,
    /// Where the extension writes the provider report.
    report_path: OnceLock<PathBuf>,
    /// Runs after an answer for the current generation changed what is known.
    listener: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Default for KnownModels {
    fn default() -> Self {
        Self {
            known: Mutex::default(),
            report: Mutex::default(),
            generation: AtomicU64::new(0),
            boot: rand::random(),
            report_path: OnceLock::new(),
            listener: OnceLock::new(),
        }
    }
}

impl KnownModels {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set once when the host starts: AppView is published again after each answer.
    pub fn on_change(&self, action: impl Fn() + Send + Sync + 'static) {
        let _ = self.listener.set(Box::new(action));
    }

    fn changed(&self) {
        if let Some(action) = self.listener.get() {
            action();
        }
    }

    /// Set once when the host starts: the runtime home's agent folder. The
    /// report a runtime wrote before this host started is the last known one:
    /// it is shown from the first frame, `checking` until a runtime of this
    /// host start announces its own, so a person is not kept waiting for facts
    /// that rarely change.
    pub fn read_reports_in(&self, agent_dir: PathBuf) {
        let path = agent_dir.join("jouzu-desktop").join("providers.json");
        let last = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(|report| {
                report.get("schema").and_then(Value::as_u64) == Some(REPORT_SCHEMA)
                    && report.get("providers").is_some_and(Value::is_array)
                    && report.pointer("/image/providers").is_some_and(Value::is_array)
            });
        if let Some(report) = last {
            let mut held = self.report_lock();
            if held.report.is_none() {
                held.report = Some(report);
            }
        }
        let _ = self.report_path.set(path);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The configuration generation a runtime started under. Its answers count
    /// only while no configuration change came after it.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// The configuration changed: what runtimes said before no longer holds.
    pub fn forget(&self) {
        let mut known = self.lock();
        self.generation.fetch_add(1, Ordering::SeqCst);
        *known = Known::default();
    }

    /// A runtime answered `get_available_models`.
    pub fn remember_list(&self, generation: u64, models: &[Value]) {
        let changed = {
            let mut known = self.lock();
            if generation != self.generation() || (known.answered && known.models.as_slice() == models) {
                false
            } else {
                known.models = models.to_vec();
                known.answered = true;
                true
            }
        };
        if changed {
            self.changed();
        }
    }

    /// A blank runtime (warm, or a new conversation's) reported its model.
    pub fn remember_start_model(&self, generation: u64, model: Option<&Value>) {
        let changed = {
            let mut known = self.lock();
            let model = model.filter(|model| model.get("id").is_some()).cloned();
            if generation != self.generation() || known.start_model == model {
                false
            } else {
                known.start_model = model;
                true
            }
        };
        if changed {
            self.changed();
        }
    }

    /// The models block of AppView: `updating` until a runtime of the current
    /// generation answered.
    pub fn models_view(&self) -> Value {
        let known = self.lock();
        let generation = self.generation();
        json!({
            "generation": known.answered.then_some(generation),
            "state": if known.answered { "ready" } else { "updating" },
            "list": known.models,
            "startModel": known.start_model,
        })
    }

    fn report_lock(&self) -> std::sync::MutexGuard<'_, Report> {
        self.report.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The generation a runtime is started under, as the extension stamps its
    /// report (`JOUZU_DESKTOP_CONFIG_GENERATION`).
    pub fn report_token(&self, generation: u64) -> String {
        format!("{:016x}-{generation}", self.boot)
    }

    /// The extension announced a report (`setStatus` text `"<token> …"`). It
    /// is read when the token is the current generation's.
    pub fn announced(&self, text: &str) {
        let current = self.report_token(self.generation());
        if text.split_whitespace().next() != Some(current.as_str()) {
            return;
        }
        let Some(path) = self.report_path.get() else {
            return;
        };
        let Some(report) = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            return;
        };
        if self.remember_report(report) {
            self.changed();
        }
    }

    fn remember_report(&self, report: Value) -> bool {
        let current = self.report_token(self.generation());
        if report.get("generation").and_then(Value::as_str) != Some(current.as_str()) {
            return false;
        }
        let mut held = self.report_lock();
        if held.report.as_ref() == Some(&report) {
            return false;
        }
        held.report = Some(report);
        true
    }

    /// A runtime of `generation` answered and announced no report in time:
    /// the provider facts are unavailable, with `reason`. A later announcement
    /// still replaces this.
    pub fn missing(&self, generation: u64, reason: &str) {
        if generation != self.generation() || self.fresh() {
            return;
        }
        {
            let mut held = self.report_lock();
            if held.missing.as_ref().is_some_and(|(seen, _)| *seen == generation) {
                return;
            }
            held.missing = Some((generation, reason.to_string()));
        }
        self.changed();
    }

    fn fresh(&self) -> bool {
        let current = self.report_token(self.generation());
        self.report_lock()
            .report
            .as_ref()
            .and_then(|report| report.get("generation"))
            .and_then(Value::as_str)
            == Some(current.as_str())
    }

    /// `ready` with a report for the current generation, `unavailable` with a
    /// reason when its runtime announced none, else `checking`.
    fn report_state(&self) -> (&'static str, Option<String>) {
        if self.fresh() {
            return ("ready", None);
        }
        let generation = self.generation();
        match &self.report_lock().missing {
            Some((seen, reason)) if *seen == generation => ("unavailable", Some(reason.clone())),
            _ => ("checking", None),
        }
    }

    /// The providers block of AppView: every provider the runtime has, with its
    /// facts. The last list stays for reference while the next is checked.
    pub fn providers_view(&self) -> Value {
        let (state, reason) = self.report_state();
        let held = self.report_lock();
        let list = held
            .report
            .as_ref()
            .and_then(|report| report.get("providers"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        json!({ "state": state, "reason": reason, "list": list })
    }

    /// The report part of AppView's tools block: the image offer, and the
    /// state of the report it comes from. The last offer stays for reference.
    pub fn image_view(&self) -> (Value, &'static str, Option<String>) {
        let (state, reason) = self.report_state();
        let held = self.report_lock();
        let image = held
            .report
            .as_ref()
            .and_then(|report| report.get("image"))
            .cloned()
            .unwrap_or(Value::Null);
        (image, state, reason)
    }

    /// The latest list a runtime answered; empty when none has yet.
    pub fn list(&self) -> Vec<Value> {
        self.lock().models.clone()
    }

    /// The model a blank runtime last reported at start.
    pub fn start_model(&self) -> Option<Value> {
        self.lock().start_model.clone()
    }

    /// The listed entry for `provider`/`id`, as the runtime described it.
    pub fn find(&self, provider: &str, id: &str) -> Option<Value> {
        self.lock()
            .models
            .iter()
            .find(|model| is_model(model, provider, id))
            .cloned()
    }
}

/// The status key Desktop's extension announces its provider report under.
/// The provider report schema this host reads (`report.mjs` `SCHEMA`).
const REPORT_SCHEMA: u64 = 2;

pub const REPORT_STATUS_KEY: &str = "jouzu-desktop-providers";

/// The text of a provider report announcement, when `record` is one: an
/// `extension_ui_request` `setStatus` under `REPORT_STATUS_KEY`.
pub fn announcement(record: &Value) -> Option<&str> {
    if record.get("type").and_then(Value::as_str) != Some("extension_ui_request")
        || record.get("method").and_then(Value::as_str) != Some("setStatus")
        || record.get("statusKey").and_then(Value::as_str) != Some(REPORT_STATUS_KEY)
    {
        return None;
    }
    record.get("statusText").and_then(Value::as_str)
}

/// Whether a runtime model entry is `provider`/`id`.
pub fn is_model(model: &Value, provider: &str, id: &str) -> bool {
    model.get("provider").and_then(Value::as_str) == Some(provider)
        && model.get("id").and_then(Value::as_str) == Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answers_from_before_a_configuration_change_are_not_taken() {
        let known = KnownModels::new();
        let before = known.generation();
        known.remember_list(before, &[json!({ "provider": "a", "id": "x" })]);
        assert_eq!(known.list().len(), 1);
        known.forget();
        assert!(known.list().is_empty());
        // A runtime started before the change answers late: ignored.
        known.remember_list(before, &[json!({ "provider": "a", "id": "x" })]);
        assert!(known.list().is_empty());
        known.remember_list(known.generation(), &[json!({ "provider": "b", "id": "y" })]);
        assert!(known.find("b", "y").is_some());
        assert!(known.find("a", "x").is_none());
    }

    #[test]
    fn models_are_updating_until_the_current_generation_answers() {
        let known = KnownModels::new();
        let calls = std::sync::Arc::new(AtomicU64::new(0));
        let counter = calls.clone();
        known.on_change(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(known.models_view()["state"], "updating");
        let before = known.generation();
        known.remember_list(before, &[]);
        // An empty list is an answer.
        assert_eq!(known.models_view()["state"], "ready");
        assert_eq!(known.models_view()["generation"], before);
        known.forget();
        assert_eq!(known.models_view()["state"], "updating");
        known.remember_list(before, &[json!({ "provider": "a", "id": "x" })]);
        assert_eq!(known.models_view()["state"], "updating");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        known.remember_list(known.generation(), &[json!({ "provider": "a", "id": "x" })]);
        // The same answer again publishes nothing.
        known.remember_list(known.generation(), &[json!({ "provider": "a", "id": "x" })]);
        assert_eq!(known.models_view()["state"], "ready");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    fn write_report(folder: &std::path::Path, generation: &str) {
        std::fs::create_dir_all(folder.join("jouzu-desktop")).unwrap();
        std::fs::write(
            folder.join("jouzu-desktop/providers.json"),
            json!({
                "schema": 2,
                "generation": generation,
                "providers": [{ "id": "shisa", "name": "Shisa", "configured": true, "credential": "oauth" }],
                "image": { "usable": true, "providers": [] }
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn the_report_of_an_earlier_host_start_is_shown_until_a_new_one_arrives() {
        let folder = tempfile::tempdir().unwrap();
        write_report(folder.path(), "0000000000000000-3");
        let known = KnownModels::new();
        known.read_reports_in(folder.path().to_path_buf());
        // Shown from the first frame, still being checked.
        let view = known.providers_view();
        assert_eq!(view["state"], "checking");
        assert_eq!(view["list"][0]["name"], "Shisa");
        assert_eq!(known.image_view().0["usable"], true);
        let token = known.report_token(known.generation());
        write_report(folder.path(), &token);
        known.announced(&format!("{token} t"));
        assert_eq!(known.providers_view()["state"], "ready");
        // Another schema is not read.
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(other.path().join("jouzu-desktop")).unwrap();
        std::fs::write(other.path().join("jouzu-desktop/providers.json"), json!({ "schema": 1, "providers": [], "image": { "providers": [] } }).to_string()).unwrap();
        let fresh = KnownModels::new();
        fresh.read_reports_in(other.path().to_path_buf());
        assert_eq!(fresh.providers_view()["list"], json!([]));
    }

    #[test]
    fn a_report_is_read_when_announced_for_the_current_generation() {
        let folder = tempfile::tempdir().unwrap();
        let known = KnownModels::new();
        known.read_reports_in(folder.path().to_path_buf());
        assert_eq!(known.providers_view()["state"], "checking");
        assert_eq!(known.image_view().1, "checking");
        let token = known.report_token(known.generation());
        // A report from an earlier host start is not taken, even when announced.
        write_report(folder.path(), "0000000000000000-0");
        known.announced("0000000000000000-0 t");
        assert_eq!(known.providers_view()["state"], "checking");
        // The file is read only on an announcement for the current generation.
        write_report(folder.path(), &token);
        known.announced("ffffffffffffffff-9 t");
        assert_eq!(known.providers_view()["state"], "checking");
        known.announced(&format!("{token} 2026-12-01T00:00:00Z"));
        let view = known.providers_view();
        assert_eq!(view["state"], "ready");
        assert_eq!(view["list"][0]["name"], "Shisa");
        assert_eq!(known.image_view().1, "ready");
        // A configuration change: checking again, the old list kept for reference.
        known.forget();
        let view = known.providers_view();
        assert_eq!(view["state"], "checking");
        assert_eq!(view["list"][0]["id"], "shisa");
        assert_ne!(known.report_token(known.generation()), token);
    }

    #[test]
    fn a_runtime_that_announced_nothing_makes_the_facts_unavailable_until_one_does() {
        let folder = tempfile::tempdir().unwrap();
        let known = KnownModels::new();
        known.read_reports_in(folder.path().to_path_buf());
        let generation = known.generation();
        // An older generation's runtime says nothing about this one.
        known.forget();
        known.missing(generation, "late");
        assert_eq!(known.providers_view()["state"], "checking");
        let generation = known.generation();
        known.missing(generation, "The provider report was not announced.");
        let view = known.providers_view();
        assert_eq!(view["state"], "unavailable");
        assert_eq!(view["reason"], "The provider report was not announced.");
        let (_, state, reason) = known.image_view();
        assert_eq!(state, "unavailable");
        assert!(reason.is_some());
        // A late announcement replaces it.
        write_report(folder.path(), &known.report_token(generation));
        known.announced(&known.report_token(generation));
        assert_eq!(known.providers_view()["state"], "ready");
        // And a report already there is not taken back.
        known.missing(generation, "again");
        assert_eq!(known.providers_view()["state"], "ready");
    }
}
