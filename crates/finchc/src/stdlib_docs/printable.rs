//! Which public library types can be printed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use finch_sema::{
    DefId, Ty, WellKnown,
    collect::{DefKind, SemaContext},
    traits::satisfies_builtin_trait,
};

use super::audit::{assert_reviewed, library, public_types, qualified};

/// Structs and enums with neither `Display` nor `Debug`, and why.
const NOT_DATA: &[(&str, &[&str])] = &[
    (
        "is a live connection, listener or pool",
        &[
            "connections.Link",
            "connections.MemoryPendingConnection",
            "connections.MemoryWireTransport",
            "connections.Pool",
            "connections.Turns",
            "connections.WireListener",
            "connections.WireStream",
            "http.UpgradedSocket",
            "redis.RedisPool",
            "sql.SqlPool",
            "sql.UndoneTransaction",
            "sqlite.SqlitePool",
            "sync.ActorCell",
            "sync.ConcurrentMap",
            "sync.ConcurrentSet",
        ],
    ),
    (
        "performs requests or opens connections, sometimes with credentials",
        &[
            "connections.HttpConnectWireConnector",
            "connections.IdentityWireUpgrader",
            "connections.MemoryWireConnector",
            "connections.Socks5WireConnector",
            "connections.TcpWireConnector",
            "connections.TlsWireUpgrader",
            "connections.UpgradingWireConnector",
            "connections.WireDialer",
            "connections.XorWireUpgrader",
            "dns.DnsClient",
            "dns.Resolver",
            "http.BearerAuthTransport",
            "http.Client",
            "http.DefaultHeadersTransport",
            "http.GreenHttp1Transport",
            "http.HeaderSourceTransport",
            "http.NativeHttpTransport",
            "http.RetryingTransport",
            "io.HttpConnectConnector",
            "io.Socks5Connector",
            "io.TcpConnector",
        ],
    ),
    (
        "holds a callback or handlers",
        &[
            "http.Intake",
            "http.Router",
            "http.RouterBuilder",
            "http.UpgradeReply",
            "sql.RowBlock",
        ],
    ),
    (
        "reads its items on demand",
        &[
            "fs.Walk",
            "http.Part",
            "iter.PullIterable",
            "ranges.ReversibleView",
            "ranges.View",
            "watch.WatchBatches",
            "watch.WatchStreamSource",
        ],
    ),
    (
        "writes or records somewhere else",
        &[
            "io.TeeWriter",
            "log.ConsoleSink",
            "log.FanoutSink",
            "log.LevelFilterSink",
            "log.Logger",
            "log.RedactingSink",
            "trace.Tracer",
        ],
    ),
    ("grants access to an open directory", &["fs.Root"]),
    (
        "has no values and only groups functions",
        &["cli.Arg", "cli.Flag", "cli.Opt"],
    ),
];

/// A conditional implementation counts. Its bounds name what the type
/// arguments need, for example `BodyError<E>` where `E` is printable.
fn has(ctx: &SemaContext, id: DefId, wanted: WellKnown) -> bool {
    let prelude = Ty::Enum {
        def: id,
        args: vec![],
    };
    ctx.enums.contains_key(&id) && satisfies_builtin_trait(&prelude, wanted, |_, _| true)
        || ctx
            .conformances
            .iter()
            .any(|c| c.trait_def == wanted.def_id() && c.target_ty.nominal_def() == Some(id))
}

/// Every nominal type in the error position of a `Result` inside `ty`.
fn errors(ty: &Ty, in_error: bool, out: &mut BTreeSet<DefId>) {
    if in_error && let Some(id) = ty.nominal_def() {
        out.insert(id);
    }
    match ty {
        Ty::Result { ok, err } => {
            errors(ok, false, out);
            errors(err, true, out);
        }
        // An argument of a generic error is an error too: `TimeoutError<IOError>`.
        Ty::Enum { args, .. } => args.iter().for_each(|arg| errors(arg, in_error, out)),
        Ty::Struct { args, .. } | Ty::Class { args, .. } | Ty::Opaque { args, .. } => {
            args.iter().for_each(|arg| errors(arg, false, out));
        }
        Ty::Optional(item) | Ty::Array(item) | Ty::Set(item) => errors(item, false, out),
        Ty::Dict(key, value) => {
            errors(key, false, out);
            errors(value, false, out);
        }
        Ty::Tuple(fields) => fields.iter().for_each(|f| errors(&f.ty, false, out)),
        Ty::Fn { params, ret, .. } => {
            params.iter().for_each(|p| errors(p, false, out));
            errors(ret, false, out);
        }
        _ => {}
    }
}

/// The types that hold data. A class or an actor has an identity instead.
const DATA: &[DefKind] = &[DefKind::Struct, DefKind::Enum];

#[test]
fn every_public_error_can_be_printed() {
    let ctx = library();
    let mut found = BTreeSet::new();
    for sig in ctx.funcs.values().filter(|sig| sig.vis.is_pub()) {
        errors(&sig.ret_ty, false, &mut found);
        for param in &sig.params {
            errors(&param.ty, false, &mut found);
        }
    }
    // An error can also carry another one that no function returns directly.
    let mut pending: Vec<_> = found.iter().copied().collect();
    while let Some(id) = pending.pop() {
        for ty in ctx.enums.get(&id).into_iter().flat_map(|e| {
            e.cases
                .iter()
                .flat_map(|case| case.payload.iter())
                .filter(|ty| ty.nominal_def().is_some())
        }) {
            let inner = ty.nominal_def().unwrap();
            if ctx.defs[&inner].vis.is_pub()
                && ctx.def_name(inner).ends_with("Error")
                && found.insert(inner)
            {
                pending.push(inner);
            }
        }
    }
    found.remove(&WellKnown::Never.def_id());
    assert!(
        found.len() >= 40,
        "found only {} library errors",
        found.len()
    );

    let mut missing = Vec::new();
    for id in found {
        for (wanted, form) in [(WellKnown::Display, "Display"), (WellKnown::Debug, "Debug")] {
            if !has(&ctx, id, wanted) {
                missing.push(format!("implement {form} for {}", qualified(&ctx, id)));
            }
        }
    }
    missing.sort();
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

#[test]
fn public_data_types_have_a_text_form_or_a_reason() {
    let ctx = library();
    let excused: BTreeSet<_> = NOT_DATA
        .iter()
        .flat_map(|(_, names)| names.iter().map(ToString::to_string))
        .collect();
    let silent: BTreeSet<_> = public_types(&ctx, DATA)
        .filter(|def| {
            def.id != WellKnown::Never.def_id()
                && !has(&ctx, def.id, WellKnown::Display)
                && !has(&ctx, def.id, WellKnown::Debug)
        })
        .map(|def| qualified(&ctx, def.id))
        .collect();
    assert_reviewed(&silent, &excused, "NOT_DATA", "derive Debug");
}

/// A synthesized `Debug` prints every stored field. These types hold a field
/// that is secret by definition, so each writes its own and leaves it out.
#[test]
fn types_that_hold_a_secret_write_their_own_debug() {
    let ctx = library();
    for name in [
        "crypto.Ed25519SigningKey",
        "crypto.SymmetricKey",
        "crypto.X25519SecretKey",
        "mysql.MySqlConfig",
        "postgres.PostgresConfig",
        "redis.RedisOptions",
        "tls.SelfSignedIdentity",
        "tls.TlsClientConfig",
        "tls.TlsServerConfig",
    ] {
        let def = public_types(&ctx, DATA)
            .find(|def| qualified(&ctx, def.id) == name)
            .unwrap();
        let debug = ctx
            .conformances
            .iter()
            .find(|c| {
                c.trait_def == WellKnown::Debug.def_id()
                    && c.target_ty.nominal_def() == Some(def.id)
            })
            .unwrap();
        assert!(!debug.is_synthesized, "{name} derives Debug");
    }
}
