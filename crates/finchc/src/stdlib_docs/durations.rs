//! Times in the public library are `time.Duration`, not numbers.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use finch_sema::{
    DefId, Ty,
    collect::{DefKind, SemaContext},
    hir::FuncKind,
};

use super::audit::{assert_reviewed, library, public_types, qualified};

/// Words in a name that say that it is a time or the unit of one.
const TIME_WORDS: &[&str] = &[
    "age",
    "deadline",
    "delay",
    "duration",
    "elapsed",
    "every",
    "expires",
    "expiring",
    "expiry",
    "flush",
    "grace",
    "hours",
    "idle",
    "interval",
    "micros",
    "microseconds",
    "millis",
    "milliseconds",
    "minutes",
    "ms",
    "nanos",
    "nanoseconds",
    "pause",
    "seconds",
    "secs",
    "sleep",
    "timed",
    "timeout",
    "ttl",
    "waiting",
    "within",
];

/// Names that say a time and hold a number, and why.
const NUMBERS: &[(&str, &[&str])] = &[
    (
        "makes a `Duration` or reads one",
        &[
            "time.Duration.asMilliseconds",
            "time.Duration.asSeconds",
            "time.Duration.hours(_:)",
            "time.Duration.millis",
            "time.Duration.milliseconds(_:)",
            "time.Duration.minutes(_:)",
            "time.Duration.seconds(_:)",
        ],
    ),
    (
        "is a point in time, or a signed step on the calendar",
        &[
            "datetime.CivilTime.fromNanosSinceMidnight(_:)",
            "datetime.CivilTime.nanosSinceMidnight",
            "datetime.CivilTime.secondsSinceMidnight",
            "datetime.FixedClock.advancing(seconds:)",
            "datetime.Instant.addNanos(_:)",
            "datetime.Instant.addSeconds(_:)",
            "datetime.Instant.epochSeconds",
            "datetime.Instant.fromEpochMillis(_:)",
            "datetime.Instant.fromEpochNanos(nanos:)",
            "datetime.Instant.fromEpochNanos(seconds:)",
            "datetime.Instant.fromEpochSeconds(_:)",
            "datetime.Instant.toEpochMillis",
            "datetime.Instant.toEpochSeconds",
            "datetime.Span.hours",
            "datetime.Span.hours(_:)",
            "datetime.Span.minutes",
            "datetime.Span.minutes(_:)",
            "datetime.Span.nanoseconds",
            "datetime.Span.nanoseconds(_:)",
            "datetime.Span.seconds",
            "datetime.Span.seconds(_:)",
            "datetime.Span.withHours(_:)",
            "datetime.Span.withMinutes(_:)",
            "datetime.Span.withNanoseconds(_:)",
            "datetime.Span.withSeconds(_:)",
            "datetime.UtcOffset.fromHoursMinutes(hours:)",
            "datetime.UtcOffset.fromHoursMinutes(minutes:)",
            "datetime.UtcOffset.fromSeconds(_:)",
            "datetime.UtcOffset.totalSeconds",
            "fs.Metadata.modifiedEpochSeconds",
            "fs.Metadata.modifiedNanos",
        ],
    ),
    (
        "is a measurement in microseconds, which a `Duration` would round",
        &[
            "log.Instant.elapsedMicros",
            "log.Instant.fromMicros(_:)",
            "log.Instant.micros",
            "log.LogRecord.elapsedMicros",
            "trace.CompletedSpan.durationMicros",
            "trace.CompletedSpan.startMicros",
            "trace.Instant.elapsedMicros",
            "trace.Instant.fromMicros(_:)",
            "trace.Instant.micros",
            "trace.SpanEvent.offsetMicros",
        ],
    ),
    (
        "is the field of a DNS record, in seconds",
        &["dns.DnsRecord.ttl"],
    ),
    (
        "counts connections",
        &[
            "connections.Pool.idleCount",
            "redis.RedisPool.idleCount",
            "sql.SqlPool.idleCount",
            "sqlite.SqlitePool.idleCount",
        ],
    ),
];

fn words(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut lower = false;
    for c in name.chars() {
        if c == '_' || c.is_uppercase() && lower {
            words.push(String::new());
        }
        lower = c.is_lowercase() || c.is_ascii_digit();
        if c != '_' {
            words.last_mut().unwrap().extend(c.to_lowercase());
        }
    }
    words
}

fn says_time(name: &str) -> bool {
    words(name).iter().any(|w| TIME_WORDS.contains(&w.as_str()))
}

fn holds_number(ty: &Ty) -> bool {
    match ty {
        Ty::Optional(item) | Ty::Array(item) => holds_number(item),
        Ty::Result { ok, .. } => holds_number(ok),
        Ty::Tuple(fields) => fields.iter().any(|f| holds_number(&f.ty)),
        ty => matches!(ty, Ty::Int(_) | Ty::Float64),
    }
}

/// `module.Type.function(label:)` for every public place with such a name and a number.
fn numbers(ctx: &SemaContext) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let public =
        |id: Option<DefId>| id.is_none_or(|id| ctx.defs.get(&id).is_none_or(|d| d.vis.is_pub()));
    for sig in ctx.funcs.values() {
        let owner = sig.owner_def.or(sig.trait_def);
        // An implementation repeats its trait, and a generated `init` or `copy` its fields.
        if !(sig.vis.is_pub() || sig.trait_def.is_some())
            || !public(owner)
            || !public(sig.trait_def)
            || sig.impl_id.is_some() && sig.trait_def.is_some()
            || matches!(
                sig.kind,
                FuncKind::SynthesizedInit | FuncKind::SynthesizedCopy
            )
        {
            continue;
        }
        let place = owner.filter(|id| ctx.defs.contains_key(id)).map_or_else(
            || ctx.modules[&sig.module_id].name.clone(),
            |id| qualified(ctx, id),
        );
        if says_time(&sig.name) && holds_number(&sig.ret_ty) {
            found.insert(format!("{place}.{}", sig.name));
        }
        for param in &sig.params {
            let label = param.ext_label.as_deref().unwrap_or("_");
            let named = says_time(label)
                || says_time(&param.int_name)
                || label == "_" && says_time(&sig.name);
            if named && holds_number(&param.ty) {
                found.insert(format!("{place}.{}({label}:)", sig.name));
            }
        }
    }
    for def in public_types(ctx, &[DefKind::Struct, DefKind::Class, DefKind::Enum]) {
        let name = qualified(ctx, def.id);
        let fields = (ctx.structs.get(&def.id).map(|s| &s.fields))
            .or_else(|| ctx.classes.get(&def.id).map(|c| &c.fields));
        for field in fields.into_iter().flatten() {
            if field.vis.is_pub() && says_time(&field.name) && holds_number(&field.ty) {
                found.insert(format!("{name}.{}", field.name));
            }
        }
        for case in ctx.enums.get(&def.id).into_iter().flat_map(|e| &e.cases) {
            if says_time(&case.name) && case.payload.iter().any(holds_number) {
                found.insert(format!("{name}.{}", case.name));
            }
        }
    }
    for id in ctx.module_lets.keys() {
        let (def, item) = (&ctx.defs[id], &ctx.module_lets[id]);
        if def.vis.is_pub() && says_time(&def.name) && holds_number(&item.ty) {
            found.insert(qualified(ctx, *id));
        }
    }
    found
}

#[test]
fn public_times_are_durations_or_have_a_reason() {
    let listed = NUMBERS
        .iter()
        .flat_map(|(_, names)| names.iter().map(ToString::to_string))
        .collect();
    assert_reviewed(
        &numbers(&library()),
        &listed,
        "NUMBERS",
        "use `time.Duration`",
    );
}

/// The check has to see each kind of place, or an empty result means nothing.
#[test]
fn a_time_that_is_a_number_is_found_by_its_name() {
    for name in [
        "timeoutMs",
        "delay",
        "waitingAtMost",
        "MAX_IDLE_SECONDS",
        "elapsedMillis",
    ] {
        assert!(says_time(name), "{name}");
    }
    for name in ["timestamp", "message", "limit", "items", "params"] {
        assert!(!says_time(name), "{name}");
    }
    let optional = Ty::Optional(Box::new(Ty::int()));
    assert!(holds_number(&optional) && !holds_number(&Ty::String));
}
