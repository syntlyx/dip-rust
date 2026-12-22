//! What the DDL builders of both directions share.

/// `CURRENT_TIMESTAMP`, `current_timestamp()`, `now()`, `CURRENT_TIMESTAMP(6)`
/// and the other spellings of "the time of the insert" in either server.
pub(super) fn is_current_timestamp(expr: &str) -> bool {
    let expr = expr.trim().to_ascii_lowercase();
    let name = match expr.split_once('(') {
        Some((name, args)) => match args.strip_suffix(')') {
            Some(precision) if precision.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => return false,
        },
        None => expr.as_str(),
    };
    matches!(
        name,
        "current_timestamp"
            | "now"
            | "localtimestamp"
            | "transaction_timestamp"
            | "statement_timestamp"
            | "clock_timestamp"
    )
}

/// Fit a name into `max` bytes, the tail replaced by a hash of the whole name
/// when it does not.
pub(super) fn shorten_ident(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    // FNV-1a
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    let mut cut = max - 9;
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}_{hash:08x}", &name[..cut])
}
