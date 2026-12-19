//! opendyv drops unparseable messages before they reach its event receiver.
//! Count them without enabling transport logs, which can include SDP.
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use tracing::{Event, Metadata, Subscriber, field, span};

static REJECTED: AtomicUsize = AtomicUsize::new(0);

pub fn rejected() -> usize {
    REJECTED.load(Relaxed)
}

pub struct Startup;

impl field::Visit for Startup {
    fn record_debug(&mut self, field: &field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message"
            && format!("{value:?}").starts_with("Rejected inbound Skydive event")
        {
            REJECTED.fetch_add(1, Relaxed);
        }
    }
}

impl Subscriber for Startup {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        m.is_event()
            && *m.level() == tracing::Level::WARN
            && m.target() == "opendyv_transceiver::peer"
    }
    fn event(&self, e: &Event<'_>) {
        e.record(&mut Startup)
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        unreachable!()
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_only_wire_parse_warnings() {
        tracing::subscriber::with_default(Startup, || {
            tracing::warn!(target:"opendyv_transceiver::peer","Rejected inbound Skydive event: {}", "private");
            tracing::warn!(target:"opendyv_transceiver::peer","unrelated");
            assert_eq!(rejected(), 1);
        });
    }
}
