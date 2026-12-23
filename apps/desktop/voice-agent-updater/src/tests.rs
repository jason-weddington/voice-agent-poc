//! Controller tests with a fake driver, gate and clock.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::*;

#[test]
fn post_update_reopen_skips_wait_and_open_without_flag() {
    assert!(!reopen_after_update_with(
        || false,
        |_| panic!("unexpected wait"),
        || panic!("unexpected reopen"),
    ));
}

#[test]
fn post_update_reopen_consumes_flag_and_waits_before_opening() {
    for opened in [true, false] {
        let flag = std::cell::Cell::new(true);
        let waited = std::cell::Cell::new(false);
        assert_eq!(
            reopen_after_update_with(
                || flag.replace(false),
                |delay| {
                    assert!(!flag.get());
                    assert_eq!(delay, std::time::Duration::from_secs(10));
                    waited.set(true);
                },
                || {
                    assert!(!flag.get());
                    assert!(waited.get());
                    opened
                },
            ),
            opened
        );
        assert!(!reopen_after_update_with(
            || flag.replace(false),
            |_| panic!("unexpected second wait"),
            || panic!("unexpected second reopen"),
        ));
    }
}

struct FakeDriver {
    config: Option<DriverConfig>,
    auto_check: AtomicBool,
    last_check: Option<u64>,
    calls: Mutex<Vec<String>>,
    callbacks: Mutex<Option<Arc<dyn DriverCallbacks>>>,
    cancel_result: Mutex<QuitCancelStart>,
}

impl FakeDriver {
    fn new(config: Option<DriverConfig>) -> Arc<Self> {
        Arc::new(Self {
            config,
            auto_check: AtomicBool::new(false),
            last_check: None,
            calls: Mutex::new(Vec::new()),
            callbacks: Mutex::new(None),
            cancel_result: Mutex::new(QuitCancelStart::SafeNow),
        })
    }

    fn configured(feed_is_private: bool) -> Arc<Self> {
        Self::new(Some(DriverConfig {
            config: config(),
            feed_is_private,
        }))
    }

    fn record(&self, call: &str) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.to_owned());
    }

    fn count(&self, prefix: &str) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|call| call.starts_with(prefix))
            .count()
    }

    fn callbacks(&self) -> Arc<dyn DriverCallbacks> {
        self.callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("driver started")
    }
}

impl SparkleDriver for FakeDriver {
    fn probe_config(&self) -> Option<DriverConfig> {
        self.config.clone()
    }

    fn start(&self, callbacks: Arc<dyn DriverCallbacks>) -> Result<(), DriverError> {
        *self
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(callbacks);
        Ok(())
    }

    fn auto_check(&self) -> bool {
        self.auto_check.load(Ordering::SeqCst)
    }

    fn set_auto_check(&self, enabled: bool) {
        self.record(&format!("set_auto_check:{enabled}"));
        self.auto_check.store(enabled, Ordering::SeqCst);
    }

    fn last_check_date(&self) -> Option<u64> {
        self.last_check
    }

    fn start_check(&self, session_id: u64) -> Result<(), DriverError> {
        self.record(&format!("check:{session_id}"));
        Ok(())
    }

    fn reply_offer(&self, session_id: u64, download: bool) -> Result<(), DriverError> {
        self.record(&format!("offer:{session_id}:{download}"));
        Ok(())
    }

    fn reply_install(&self, session_id: u64) -> Result<(), DriverError> {
        self.record(&format!("install:{session_id}"));
        Ok(())
    }

    fn cancel_for_ordinary_quit(&self, session_id: u64) -> QuitCancelStart {
        self.record(&format!("cancel:{session_id}"));
        *self
            .cancel_result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn arm_quit_timeout(&self, _session_id: u64, _delay_secs: u64) {}

    fn disarm_quit_timeout(&self) {}

    fn reply_appkit_terminate(&self, allow: bool) {
        self.record(&format!("appkit:{allow}"));
    }

    fn shutdown(&self) {}
}

#[derive(Default)]
struct FakeGate {
    refuse: AtomicBool,
    reserved: AtomicU64,
    released: AtomicU64,
}

impl InstallGate for FakeGate {
    fn try_begin_update_install(&self) -> Result<(), InstallRefused> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(InstallRefused);
        }
        let _previous = self.reserved.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn release_update_install(&self) {
        let _previous = self.released.fetch_add(1, Ordering::SeqCst);
    }
}

struct FixedClock(u64);

impl UpdaterClock for FixedClock {
    fn now_secs(&self) -> u64 {
        self.0
    }
}

fn config() -> UpdateConfig {
    UpdateConfig {
        installed_version: "0.1.0".to_owned(),
        installed_build: "30".to_owned(),
    }
}

type Fixture = (
    Arc<Controller<FakeDriver, FakeGate, FixedClock>>,
    Arc<FakeDriver>,
    Arc<FakeGate>,
    Arc<Mutex<Vec<UpdaterSnapshot>>>,
    Arc<AtomicU64>,
);

fn fixture(driver: Arc<FakeDriver>) -> Fixture {
    let gate = Arc::new(FakeGate::default());
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let exits = Arc::new(AtomicU64::new(0));
    let sink = Arc::clone(&emitted);
    let exit_counter = Arc::clone(&exits);
    let controller = Controller::start(
        Arc::clone(&driver),
        Arc::clone(&gate),
        Arc::new(FixedClock(1_700_000_000)),
        "0.1.0".to_owned(),
        Arc::new(move |snapshot| {
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(snapshot);
        }),
        Arc::new(move || {
            let _previous = exit_counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    (controller, driver, gate, emitted, exits)
}

fn tag(snapshot: &UpdaterSnapshot) -> String {
    serde_json::to_value(&snapshot.status).expect("serialize status")["status"]
        .as_str()
        .expect("status tag")
        .to_owned()
}

fn last_check(snapshot: &UpdaterSnapshot) -> serde_json::Value {
    serde_json::to_value(&snapshot.status).expect("serialize status")["lastSuccessfulCheck"].clone()
}

/// Drives a configured controller to `readyToRestart` and returns the session id.
fn stage_update(
    controller: &Arc<Controller<FakeDriver, FakeGate, FixedClock>>,
    driver: &FakeDriver,
) -> u64 {
    drop(controller.act(UpdaterAction::Check));
    let callbacks = driver.callbacks();
    callbacks.on_update_found(1, "0.2.0".to_owned(), "31".to_owned(), None);
    drop(controller.act(UpdaterAction::Download));
    callbacks.on_ready_to_install(1);
    1
}

#[test]
fn unconfigured_controller_reports_unconfigured_and_never_calls_the_driver() {
    let (controller, driver, gate, emitted, _exits) = fixture(FakeDriver::new(None));
    let snapshot = controller.snapshot();
    assert_eq!(tag(&snapshot), "unconfigured", "initial state");
    assert!(!snapshot.auto_check, "autoCheck is false when unconfigured");
    for action in [
        UpdaterAction::Check,
        UpdaterAction::Download,
        UpdaterAction::Install,
    ] {
        let after = controller.act(action);
        assert_eq!(tag(&after), "unconfigured", "{action:?} stays unconfigured");
    }
    let after = controller.set_auto_check(true);
    assert_eq!(
        tag(&after),
        "unconfigured",
        "set_auto_check stays unconfigured"
    );
    assert!(!after.auto_check, "autoCheck stays false");
    assert_eq!(driver.count("check"), 0, "driver check never called");
    assert_eq!(driver.count("offer"), 0, "driver download never called");
    assert_eq!(driver.count("install"), 0, "driver install never called");
    assert_eq!(
        driver.count("set_auto_check"),
        0,
        "driver auto-check never set"
    );
    assert_eq!(
        gate.reserved.load(Ordering::SeqCst),
        0,
        "gate never reserved"
    );
    assert!(
        emitted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
        "no event is emitted for an unconfigured build"
    );
}

#[test]
fn two_checks_while_one_is_in_flight_call_the_driver_once() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    let first = controller.act(UpdaterAction::Check);
    let second = controller.act(UpdaterAction::Check);
    assert_eq!(tag(&first), "checking", "first check");
    assert_eq!(tag(&second), "checking", "second check coalesces");
    assert_eq!(driver.count("check"), 1, "one driver check");
}

#[test]
fn failed_check_is_an_error_with_unchanged_last_check_and_a_private_feed_hint() {
    for (private, expected_hint) in [(true, true), (false, false)] {
        let driver = FakeDriver::configured(private);
        let (controller, driver, _gate, _emitted, _exits) = fixture(driver);
        drop(controller.act(UpdaterAction::Check));
        driver
            .callbacks()
            .on_check_error(1, DriverCheckError::UnreachableNetwork);
        let snapshot = controller.snapshot();
        assert_eq!(tag(&snapshot), "error", "failed check is an error");
        let value = serde_json::to_value(&snapshot.status).expect("serialize");
        assert_eq!(value["kind"], "check", "error kind");
        assert_eq!(
            value["localNetworkHintEligible"], expected_hint,
            "hint for private={private}"
        );
        assert_eq!(
            last_check(&snapshot),
            serde_json::Value::Null,
            "a failed check never sets lastSuccessfulCheck"
        );
    }
}

#[test]
fn failed_check_keeps_an_earlier_successful_check() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    drop(controller.act(UpdaterAction::Check));
    driver.callbacks().on_no_update(1);
    let up_to_date = controller.snapshot();
    assert_eq!(tag(&up_to_date), "upToDate", "no update is up to date");
    assert_eq!(
        last_check(&up_to_date),
        1_700_000_000_u64,
        "success stamps the time"
    );
    drop(controller.act(UpdaterAction::Check));
    driver.callbacks().on_check_error(2, DriverCheckError::Tls);
    let failed = controller.snapshot();
    assert_eq!(tag(&failed), "error", "second check failed");
    assert_eq!(
        last_check(&failed),
        1_700_000_000_u64,
        "failure keeps the earlier stamp"
    );
}

#[test]
fn auto_check_is_read_from_the_driver_at_start_and_after_every_set() {
    let driver = FakeDriver::configured(false);
    driver.auto_check.store(true, Ordering::SeqCst);
    let (controller, driver, _gate, emitted, _exits) = fixture(driver);
    assert!(
        controller.snapshot().auto_check,
        "start reads autoCheck from the driver"
    );

    let off = controller.set_auto_check(false);
    assert!(!off.auto_check, "set returns the read-back value");
    assert_eq!(
        driver.count("set_auto_check:false"),
        1,
        "value forwarded to the driver"
    );
    assert_eq!(
        emitted.lock().unwrap_or_else(PoisonError::into_inner).len(),
        1,
        "the change is emitted"
    );
    let on = controller.set_auto_check(true);
    assert!(on.auto_check, "set true reads back true");
    assert_eq!(
        driver.count("set_auto_check:true"),
        1,
        "second value forwarded"
    );
}

#[test]
fn scheduled_check_moves_to_available_without_downloading() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    let callbacks = driver.callbacks();
    let sid = callbacks
        .on_scheduled_check()
        .expect("scheduled check allowed");
    assert_eq!(
        tag(&controller.snapshot()),
        "checking",
        "scheduled check shows checking"
    );
    callbacks.on_update_found(
        sid,
        "0.2.0".to_owned(),
        "31".to_owned(),
        Some("Notes".to_owned()),
    );
    let snapshot = controller.snapshot();
    assert_eq!(
        tag(&snapshot),
        "available",
        "an update only becomes available"
    );
    assert_eq!(
        snapshot.offer,
        Some(OfferedUpdate {
            version: "0.2.0".to_owned(),
            build: "31".to_owned(),
            release_notes: Some("Notes".to_owned()),
        }),
        "offer is retained"
    );
    assert_eq!(
        last_check(&snapshot),
        1_700_000_000_u64,
        "available stamps the check"
    );
    assert_eq!(
        driver.count("offer:1:true"),
        0,
        "nothing is downloaded automatically"
    );
}

#[test]
fn scheduled_check_is_refused_while_an_update_is_staged() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    let _sid = stage_update(&controller, &driver);
    assert_eq!(tag(&controller.snapshot()), "readyToRestart", "staged");
    assert_eq!(
        driver.callbacks().on_scheduled_check(),
        None,
        "refused while staged"
    );
}

#[test]
fn install_during_a_live_conversation_is_blocked_then_installs_once_it_ends() {
    let (controller, driver, gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    let _sid = stage_update(&controller, &driver);

    gate.refuse.store(true, Ordering::SeqCst);
    let blocked = controller.act(UpdaterAction::Install);
    assert_eq!(
        tag(&blocked),
        "blocked",
        "install during a conversation is blocked"
    );
    assert_eq!(
        driver.count("install"),
        0,
        "the driver install is not called"
    );

    gate.refuse.store(false, Ordering::SeqCst);
    let installing = controller.act(UpdaterAction::Install);
    assert_eq!(
        tag(&installing),
        "installing",
        "install after the conversation ends"
    );
    assert_eq!(driver.count("install"), 1, "exactly one driver install");
    assert_eq!(gate.reserved.load(Ordering::SeqCst), 1, "one reservation");
}

#[test]
fn failed_install_releases_the_reservation() {
    let (controller, driver, gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    let sid = stage_update(&controller, &driver);
    drop(controller.act(UpdaterAction::Install));
    driver.callbacks().on_phase_error(sid, UpdateFailure::Swap);
    assert_eq!(
        tag(&controller.snapshot()),
        "error",
        "swap failure is an error"
    );
    assert_eq!(
        gate.released.load(Ordering::SeqCst),
        1,
        "reservation released"
    );
}

#[test]
fn ordinary_quit_cancels_a_staged_update_and_never_installs() {
    let (controller, driver, _gate, _emitted, exits) = fixture(FakeDriver::configured(false));
    let _sid = stage_update(&controller, &driver);
    assert_eq!(
        controller.request_ordinary_quit(),
        AppKitTerminateDecision::TerminateNow,
        "a safe cancel lets the quit proceed"
    );
    assert_eq!(
        driver.count("cancel:1"),
        1,
        "the staged session is cancelled"
    );
    assert_eq!(driver.count("install"), 0, "quit never installs");
    assert_eq!(
        exits.load(Ordering::SeqCst),
        0,
        "no extra exit when proceeding"
    );
}

#[test]
fn ordinary_quit_while_downloading_waits_for_the_cancel_then_exits() {
    let driver = FakeDriver::configured(false);
    *driver
        .cancel_result
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = QuitCancelStart::Pending;
    let (controller, driver, _gate, _emitted, exits) = fixture(driver);
    drop(controller.act(UpdaterAction::Check));
    driver
        .callbacks()
        .on_update_found(1, "0.2.0".to_owned(), "31".to_owned(), None);
    drop(controller.act(UpdaterAction::Download));
    assert_eq!(tag(&controller.snapshot()), "downloading", "downloading");

    assert_eq!(
        controller.request_ordinary_quit(),
        AppKitTerminateDecision::TerminateLater,
        "a pending cancel defers the quit"
    );
    assert_eq!(
        driver.count("cancel:1"),
        1,
        "the download session is cancelled"
    );
    assert_eq!(driver.count("install"), 0, "quit never installs");
    assert_eq!(exits.load(Ordering::SeqCst), 0, "not exited yet");
    driver.callbacks().on_quit_cancel_confirmed(1);
    assert_eq!(
        exits.load(Ordering::SeqCst),
        1,
        "exits once the cancel is confirmed"
    );
}

#[test]
fn ordinary_quit_fails_closed_when_the_cancel_cannot_start() {
    let driver = FakeDriver::configured(false);
    *driver
        .cancel_result
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = QuitCancelStart::Failed;
    let (controller, driver, _gate, _emitted, _exits) = fixture(driver);
    let _sid = stage_update(&controller, &driver);
    assert_eq!(
        controller.request_ordinary_quit(),
        AppKitTerminateDecision::TerminateCancel,
        "a failed cancel keeps the app open"
    );
    assert_eq!(driver.count("install"), 0, "quit never installs");
}

#[test]
fn ordinary_quit_with_no_session_proceeds_without_touching_the_driver() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    assert_eq!(
        controller.request_ordinary_quit(),
        AppKitTerminateDecision::TerminateNow,
        "idle quit proceeds"
    );
    assert_eq!(driver.count("cancel"), 0, "nothing to cancel");
}

#[test]
fn offer_with_an_older_or_invalid_build_is_not_offered() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    drop(controller.act(UpdaterAction::Check));
    driver
        .callbacks()
        .on_update_found(1, "0.0.9".to_owned(), "29".to_owned(), None);
    assert_eq!(
        tag(&controller.snapshot()),
        "upToDate",
        "an older build is up to date"
    );

    drop(controller.act(UpdaterAction::Check));
    driver
        .callbacks()
        .on_update_found(2, "x".to_owned(), "abc".to_owned(), None);
    assert_eq!(
        tag(&controller.snapshot()),
        "error",
        "an invalid build is a check error"
    );
}

#[test]
fn download_progress_is_clamped_and_unknown_size_is_null() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    drop(controller.act(UpdaterAction::Check));
    let callbacks = driver.callbacks();
    callbacks.on_update_found(1, "0.2.0".to_owned(), "31".to_owned(), None);
    drop(controller.act(UpdaterAction::Download));
    callbacks.on_download_progress(1, u64::MAX, None);
    let value = serde_json::to_value(controller.snapshot().status).expect("serialize");
    assert_eq!(
        value["bytesDownloaded"], MAX_SAFE_JS_INTEGER,
        "bytes clamped"
    );
    assert_eq!(
        value["bytesTotal"],
        serde_json::Value::Null,
        "unknown size is null"
    );
}

#[test]
fn relaunch_failure_is_reported_as_a_relaunch_error() {
    let (controller, driver, _gate, _emitted, _exits) = fixture(FakeDriver::configured(false));
    let sid = stage_update(&controller, &driver);
    drop(controller.act(UpdaterAction::Install));
    driver
        .callbacks()
        .on_phase_error(sid, UpdateFailure::Relaunch);
    let value = serde_json::to_value(controller.snapshot().status).expect("serialize");
    assert_eq!(value["status"], "error", "error status");
    assert_eq!(value["kind"], "relaunch", "relaunch kind");
}

#[test]
fn inert_driver_reports_unconfigured() {
    let (controller, _driver, _gate, _emitted, _exits) = {
        let gate = Arc::new(FakeGate::default());
        let controller = Controller::start(
            Arc::new(InertDriver),
            Arc::clone(&gate),
            Arc::new(FixedClock(1)),
            "0.1.0".to_owned(),
            Arc::new(|_snapshot| {}),
            Arc::new(|| {}),
        );
        (controller, (), gate, (), ())
    };
    assert_eq!(
        tag(&controller.act(UpdaterAction::Check)),
        "unconfigured",
        "inert driver"
    );
}
