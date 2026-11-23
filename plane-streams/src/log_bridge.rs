// SPDX-License-Identifier: Apache-2.0
//! Coded tracing events forwarded to the host, copied from plane-llm's host bridge.
use busbar_plugin_abi::host::{level, Host, HostExt};
use std::fmt::{self, Write as _};
/// THE LOG BRIDGE: a `tracing` subscriber over the host the instance was opened with. The plane runs
/// each call inside it (`tracing::dispatcher::with_default`), so a codec warn reaches core's log under the
/// calling instance, and a coded one (`diag = <number>`, a number of [`crate::reply::ERRORS`])
/// carries that number. Spans are not kept.
pub struct LogBridge {
    host: &'static Host,
}

impl LogBridge {
    /// The bridge over `host`, as a dispatcher.
    #[must_use]
    pub fn dispatch(host: &'static Host) -> tracing::Dispatch {
        tracing::Dispatch::new(LogBridge { host })
    }
}

/// The host level of a `tracing` level.
fn level_of(l: &tracing::Level) -> u32 {
    match *l {
        tracing::Level::ERROR => level::ERROR,
        tracing::Level::WARN => level::WARN,
        tracing::Level::INFO => level::INFO,
        tracing::Level::DEBUG => level::DEBUG,
        _ => level::TRACE,
    }
}

/// One event's text and declared number, collected field by field.
#[derive(Default)]
struct Line {
    message: String,
    fields: String,
    diag: Option<u64>,
}

impl Line {
    fn field(&mut self, name: &str, value: fmt::Arguments<'_>) {
        let _ = write!(self.fields, " {name}={value}");
    }
}

impl tracing::field::Visit for Line {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "diag" {
            self.diag = Some(value);
        } else {
            self.field(field.name(), format_args!("{value}"));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.field(field.name(), format_args!("{value}"));
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.field(field.name(), format_args!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for LogBridge {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.host.log_enabled(level_of(metadata.level()))
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = Line::default();
        event.record(&mut line);
        line.message.push_str(&line.fields);
        let at = level_of(event.metadata().level());
        let declared = line
            .diag
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| crate::reply::ERRORS.binary_search(n).is_ok());
        match declared {
            Some(number) => self.host.log_error(at, number, &line.message),
            None => self.host.log(at, &line.message),
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}
