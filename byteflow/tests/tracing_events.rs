//! `--features tracing`: runtime diagnostics reach a global `tracing`
//! subscriber under target `byteflow`, without `BYTEFLOW_LOG` being set.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use byteflow::{std_native_table, FlowOutcome, Runtime};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// Counts `byteflow` events; a stand-in for `tracing-subscriber`.
struct Counter {
    byteflow_events: Arc<AtomicUsize>,
}

impl Subscriber for Counter {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "byteflow"
    }
    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _span: &Id, _values: &Record<'_>) {}
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    fn event(&self, event: &Event<'_>) {
        if event.metadata().target() == "byteflow" {
            self.byteflow_events.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
}

#[test]
fn runtime_events_reach_a_tracing_subscriber() -> Result<(), Box<dyn std::error::Error>> {
    let seen = Arc::new(AtomicUsize::new(0));
    // Workers run on their own threads, so the subscriber must be global.
    tracing::subscriber::set_global_default(Counter {
        byteflow_events: Arc::clone(&seen),
    })?;

    let rt = Runtime::with_natives(byteflow::samples::ping_pong(), std_native_table())?;
    let main = rt.function_index("main").ok_or("no main")?;
    let outcome = rt.spawn(main, &[])?.join();
    rt.shutdown();

    assert!(matches!(outcome, FlowOutcome::Completed(_)), "{outcome:?}");
    assert!(
        seen.load(Ordering::Relaxed) > 0,
        "spawn/finalize diagnostics should be emitted as tracing events"
    );
    Ok(())
}
