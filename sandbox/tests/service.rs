//! Services in the real sandbox (D-147): they run where commands run, confined like them,
//! several at once, and closing one kills exactly its tree.

#![cfg(target_os = "linux")]

mod common;

use std::time::{Duration, Instant};

use futures::StreamExt;
use breacher_contracts::{OpenService, Sandbox, ServiceEvent, ServiceSpec};
use breacher_sandbox::bwrap::BwrapSandbox;

use common::{Scratch, sandbox};

/// An open service and everything it has printed so far.
struct Svc {
    open: OpenService,
    seen: String,
    closed: Option<String>,
}

impl Svc {
    async fn start(sb: &BwrapSandbox, spec: ServiceSpec) -> Self {
        let open = sb.start_service(spec).await.expect("start the service");
        Self { open, seen: String::new(), closed: None }
    }

    fn cat() -> ServiceSpec {
        ServiceSpec { program: "cat".into(), args: vec![], env: vec![] }
    }

    /// Reads until the output since the last call contains `want`, within 15 s.
    async fn until(&mut self, want: &str) {
        let started = Instant::now();
        let from = self.seen.len();
        loop {
            if self.seen[from..].contains(want) {
                return;
            }
            assert!(self.closed.is_none(), "the service closed ({:?}) before {want:?}: {}", self.closed, self.seen);
            let left = Duration::from_secs(15).saturating_sub(started.elapsed());
            match tokio::time::timeout(left, self.open.events.next()).await {
                Ok(Some(ServiceEvent::Output(bytes))) => self.seen.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(Some(ServiceEvent::Closed { reason })) => self.closed = Some(reason),
                Ok(None) => panic!("the service's events ended before {want:?}: {}", self.seen),
                Err(_) => panic!("no {want:?} from the service: {}", self.seen),
            }
        }
    }

    /// Reads until the service ends; returns why.
    async fn closed(&mut self) -> String {
        let started = Instant::now();
        while self.closed.is_none() {
            let left = Duration::from_secs(15).saturating_sub(started.elapsed());
            match tokio::time::timeout(left, self.open.events.next()).await {
                Ok(Some(ServiceEvent::Output(bytes))) => self.seen.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(Some(ServiceEvent::Closed { reason })) => self.closed = Some(reason),
                Ok(None) => panic!("the events ended without Closed"),
                Err(_) => panic!("the service didn't close"),
            }
        }
        self.closed.clone().unwrap_or_default()
    }
}

#[tokio::test]
async fn a_service_runs_inside_the_sandbox_with_only_its_own_environment() {
    let scratch = Scratch::new("svc-env");
    let Some(sb) = sandbox(&scratch.workspace()) else { return };
    // The spec's variables reach the program; the sandbox's clean environment is underneath
    // (HOME=/tmp, the sandbox PATH), never the host's.
    let spec = ServiceSpec {
        program: "sh".into(),
        args: vec!["-c".into(), "printf '%s|%s|%s' \"$SVC_SECRET\" \"$HOME\" \"$PATH\"".into()],
        env: vec![("SVC_SECRET".into(), "hunter2".into())],
    };
    let mut svc = Svc::start(&sb, spec).await;
    svc.until("hunter2|/tmp|/usr/local/bin:/usr/bin:/bin").await;
    let why = svc.closed().await;
    assert!(why.contains("exited"), "{why}");
}

#[tokio::test]
async fn several_services_run_at_once_and_close_independently() {
    let scratch = Scratch::new("svc-many");
    let Some(sb) = sandbox(&scratch.workspace()) else { return };
    let mut one = Svc::start(&sb, Svc::cat()).await;
    let mut two = Svc::start(&sb, Svc::cat()).await;
    one.open.service.write(b"first\n").await.expect("write to the first");
    two.open.service.write(b"second\n").await.expect("write to the second");
    one.until("first").await;
    two.until("second").await;
    one.open.service.close().await.expect("close the first");
    let why = one.closed().await;
    assert!(why.contains("closed"), "{why}");
    assert!(one.open.service.write(b"late\n").await.is_err(), "a closed service refuses input");
    two.open.service.write(b"still-here\n").await.expect("the second is untouched");
    two.until("still-here").await;
    two.open.service.close().await.expect("close the second");
    two.closed().await;
}

#[tokio::test]
async fn a_missing_program_ends_saying_why() {
    let scratch = Scratch::new("svc-missing");
    let Some(sb) = sandbox(&scratch.workspace()) else { return };
    let mut svc =
        Svc::start(&sb, ServiceSpec { program: "breacher-no-such-program".into(), args: vec![], env: vec![] }).await;
    let why = svc.closed().await;
    assert!(why.contains("127") || why.contains("not found"), "{why}");
}

#[tokio::test]
async fn closing_a_service_kills_its_whole_tree() {
    let scratch = Scratch::new("svc-tree");
    let Some(sb) = sandbox(&scratch.workspace()) else { return };
    let spec = ServiceSpec {
        program: "sh".into(),
        args: vec!["-c".into(), "(sleep 2; touch leftover.txt) & echo ready; wait".into()],
        env: vec![],
    };
    let mut svc = Svc::start(&sb, spec).await;
    svc.until("ready").await;
    svc.open.service.close().await.expect("close the service");
    svc.closed().await;
    // Past when the sleeper would have made the file, had it lived.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!scratch.workspace().join("leftover.txt").exists(), "the service's sleeper outlived its close");
}
