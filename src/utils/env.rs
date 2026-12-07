//! Env-var parsing helpers shared across the codebase.
//!
//! Three call sites previously duplicated this logic:
//! - `project.rs`  — reading `.dip/.env` / `default.env` files
//! - `hooks.rs`    — parsing hook stdout (supports `export KEY=VALUE`, quotes)
//! - `db/mod.rs`   — parsing Docker inspect JSON env array `["KEY=VALUE", …]`

use std::collections::HashMap;

use anyhow::Result;
use serde_json::Value;

// ─── core ─────────────────────────────────────────────────────────────────────

/// Parse a single `KEY=VALUE` line into `(key, value)`.
///
/// Handles:
/// - Leading `export ` keyword (stripped)
/// - Surrounding `"…"` / `'…'` quotes on the value (stripped)
/// - `#` comments → `None`, and a comment after the value (dropped)
/// - Blank lines → `None`
/// - Values that contain `=` (only the first `=` is the separator)
pub fn parse_env_line(line: &str) -> Option<(String, String)> {
    parse_line(line).map(|(key, value, _)| (key, value.to_string()))
}

/// How a value was written, which decides what Compose does with it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Quoting {
    None,
    Double,
    Single,
}

/// `parse_env_line`, keeping the value's quoting.
fn parse_line(line: &str) -> Option<(String, &str, Quoting)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    // Strip leading `export ` keyword
    let line = line.strip_prefix("export ").unwrap_or(line);
    let (key, value) = line.split_once('=')?;
    let key = key.trim().to_string();
    // `KEY= # note`: the comment is all there is after the `=`.
    let only_a_comment = value.starts_with(char::is_whitespace) && value.trim().starts_with('#');
    if only_a_comment {
        return Some((key, "", Quoting::None));
    }
    let value = strip_inline_comment(value.trim());
    let unquoted = strip_quotes(value);
    let quoting = match value.as_bytes().first() {
        _ if unquoted.len() == value.len() => Quoting::None,
        Some(b'"') => Quoting::Double,
        _ => Quoting::Single,
    };
    Some((key, unquoted, quoting))
}

/// Drop a comment that follows the value on the same line.
///
/// Compose reads the same `.env` and drops it, so keeping it here gave one
/// variable two values: `DB_PASSWORD=secret # local` reached the services
/// that take it through `env_file` as `secret`, and the ones that take it
/// through `${DB_PASSWORD}` — from dip's environment — as `secret # local`.
///
/// Compose's rule: in an unquoted value a `#` starts a comment when
/// whitespace comes before it (`a#b` is all value); after a quoted value,
/// whatever follows the closing quote is one.
fn strip_inline_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    let quote = match bytes.first() {
        Some(&q @ (b'"' | b'\'')) => q,
        _ => {
            return match value.find(" #").or_else(|| value.find("\t#")) {
                Some(at) => value[..at].trim_end(),
                None => value,
            };
        }
    };
    // A closing quote, then whitespace and a comment. Without one the value
    // is left whole, quotes and all, for `strip_quotes`.
    let mut search_from = 1;
    while let Some(offset) = value[search_from..].find(quote as char) {
        let close = search_from + offset;
        let rest = value[close + 1..].trim_start();
        if rest.starts_with('#') && rest.len() < value.len() - close - 1 {
            return &value[..=close];
        }
        search_from = close + 1;
    }
    value
}

/// Strip exactly one pair of surrounding quotes (`"…"` or `'…'`).
///
/// Quotes are removed only when the value both starts and ends with the
/// same quote character. Unbalanced or nested quotes are left untouched.
fn strip_quotes(s: &str) -> &str {
    let bytes = s.as_bytes();
    if s.len() >= 2 && (bytes[0] == b'"' || bytes[0] == b'\'') && bytes[s.len() - 1] == bytes[0] {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

// ─── file parsing ─────────────────────────────────────────────────────────────

/// Read and parse a `KEY=VALUE` env file into a `HashMap`.
///
/// Blank lines and `#` comments are ignored.
/// Values may optionally be quoted.
///
/// Values are read the way Compose reads the same file — it does, for every
/// service that takes it as `env_file` — so that dip and the containers agree
/// on what a variable holds:
/// - unquoted and double-quoted values are interpolated (`${DB_USER}`,
///   `${PORT:-3000}`, see `interpolate`); single-quoted ones are not;
/// - in double quotes, `\n`, `\r`, `\t`, `\\` and `\"` are escapes.
///
/// A reference is looked up in the lines above it first and then in dip's own
/// environment. That is the order in which dip itself gives the file
/// precedence over the shell, and the values dip hands Compose are what
/// Compose then looks the same names up in.
pub fn parse_env_file(path: &std::path::Path) -> Result<HashMap<String, String>> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Failed to read {}: {e}", path.display()))?;
    parse_env_content(&content, &|name| std::env::var(name).ok())
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

/// `parse_env_file` on text, with `outside` for what the file does not set.
fn parse_env_content(
    content: &str,
    outside: &dyn Fn(&str) -> Option<String>,
) -> Result<HashMap<String, String>, String> {
    let mut vars: HashMap<String, String> = HashMap::new();
    for (number, line) in content.lines().enumerate() {
        let Some((key, raw, quoting)) = parse_line(line) else {
            continue;
        };
        let value = match quoting {
            Quoting::Single => raw.to_string(),
            Quoting::None | Quoting::Double => {
                let raw = if quoting == Quoting::Double {
                    unescape_double_quoted(raw)
                } else {
                    raw.to_string()
                };
                let lookup = |name: &str| vars.get(name).cloned().or_else(|| outside(name));
                interpolate(&raw, &lookup).map_err(|e| format!("line {}: {e}", number + 1))?
            }
        };
        vars.insert(key, value);
    }
    Ok(vars)
}

/// The escapes Compose honours inside double quotes.
fn unescape_double_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Expand `$NAME`, `${NAME}` and Compose's modifiers in `value`:
///
/// | Form | Gives |
/// | --- | --- |
/// | `${N:-d}` / `${N-d}` | `d` when `N` is unset or empty / unset |
/// | `${N:+r}` / `${N+r}` | `r` when `N` is set and non-empty / set |
/// | `${N:?msg}` / `${N?msg}` | an error with `msg` when `N` is unset or empty / unset |
///
/// `$$` is a literal `$`, defaults and replacements may hold references of
/// their own, and an unset variable without a default is empty — as in
/// Compose, which warns about it.
pub fn interpolate(value: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        match chars.get(i + 1) {
            Some('$') => {
                out.push('$');
                i += 2;
            }
            Some('{') => {
                let start = i + 2;
                let mut depth = 1;
                let mut end = start;
                while end < chars.len() {
                    match chars[end] {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                if end == chars.len() {
                    let rest: String = chars[i..].iter().collect();
                    return Err(format!("`{rest}` has no closing brace"));
                }
                let inner: String = chars[start..end].iter().collect();
                out.push_str(&expand_braced(&inner, lookup)?);
                i = end + 1;
            }
            Some(&c) if c == '_' || c.is_ascii_alphabetic() => {
                let start = i + 1;
                let mut end = start;
                while end < chars.len() && (chars[end] == '_' || chars[end].is_ascii_alphanumeric())
                {
                    end += 1;
                }
                let name: String = chars[start..end].iter().collect();
                out.push_str(&lookup(&name).unwrap_or_default());
                i = end;
            }
            // `$5`, `$-`, a `$` at the end: not a reference.
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    Ok(out)
}

/// The inside of one `${…}`.
fn expand_braced(inner: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let name_len = inner
        .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .unwrap_or(inner.len());
    let (name, modifier) = inner.split_at(name_len);
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return Err(format!("`${{{inner}}}` is not a variable reference"));
    }
    let value = lookup(name);
    let set = value.is_some();
    let non_empty = value.as_deref().is_some_and(|v| !v.is_empty());

    for (op, needs_value) in [
        (":-", true),
        (":+", true),
        (":?", true),
        ("-", false),
        ("+", false),
        ("?", false),
    ] {
        let Some(arg) = modifier.strip_prefix(op) else {
            continue;
        };
        let present = if needs_value { non_empty } else { set };
        return match op.trim_start_matches(':') {
            "-" if present => Ok(value.unwrap_or_default()),
            "-" => interpolate(arg, lookup),
            "+" if present => interpolate(arg, lookup),
            "+" => Ok(String::new()),
            _ if present => Ok(value.unwrap_or_default()),
            _ => {
                let message = interpolate(arg, lookup)?;
                Err(if message.is_empty() {
                    format!("{name} is required but not set")
                } else {
                    format!("{name}: {message}")
                })
            }
        };
    }
    if modifier.is_empty() {
        Ok(value.unwrap_or_default())
    } else {
        Err(format!(
            "`${{{inner}}}` is not a variable reference Compose understands"
        ))
    }
}

// ─── string parsing ───────────────────────────────────────────────────────────

/// Parse a multi-line `KEY=VALUE` string (e.g. hook stdout) into a `HashMap`.
///
/// Supports `export KEY=VALUE`, quoted values, comments, blank lines.
pub fn parse_env_str(s: &str) -> HashMap<String, String> {
    s.lines().filter_map(parse_env_line).collect()
}

// ─── Docker JSON array parsing ────────────────────────────────────────────────

/// Parse Docker inspect's env array — `["KEY=VALUE", …]` — into a `HashMap`.
///
/// Malformed or non-string entries are silently skipped.
///
/// These are a container's actual variables, not lines of a file somebody
/// wrote: everything after the first `=` is the value, as it is. A password
/// whose quotes are part of it (`- POSTGRES_PASSWORD="secret"` in list form)
/// has to come back with them, or it is not the password.
pub fn parse_env_json_array(env_array: &Value) -> HashMap<String, String> {
    let Some(arr) = env_array.as_array() else {
        return HashMap::new();
    };
    arr.iter()
        .filter_map(|entry| {
            let (key, value) = entry.as_str()?.split_once('=')?;
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

// ─── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn file(content: &str) -> HashMap<String, String> {
        let outside = |name: &str| match name {
            "HOME" => Some("/home/dev".to_string()),
            "EMPTY_OUTSIDE" => Some(String::new()),
            _ => None,
        };
        parse_env_content(content, &outside).unwrap()
    }

    #[test]
    fn a_value_can_refer_to_the_lines_above_it_and_to_the_environment() {
        let vars = file(
            "POSTGRES_USER=shop\nPOSTGRES_DB=$POSTGRES_USER\n\
             DATABASE_URL=postgres://${POSTGRES_USER}@db/${POSTGRES_DB}\nCACHE=${HOME}/.cache\n",
        );
        assert_eq!(vars["POSTGRES_DB"], "shop");
        assert_eq!(vars["DATABASE_URL"], "postgres://shop@db/shop");
        assert_eq!(vars["CACHE"], "/home/dev/.cache");
    }

    #[test]
    fn single_quotes_keep_the_dollar_signs() {
        let vars =
            file("A=x\nLITERAL='${A} costs $5'\nDOUBLE=\"${A} costs $5\"\nESCAPED=pa$$word\n");
        assert_eq!(vars["LITERAL"], "${A} costs $5");
        assert_eq!(vars["DOUBLE"], "x costs $5");
        assert_eq!(vars["ESCAPED"], "pa$word");
    }

    #[test]
    fn defaults_and_replacements_follow_compose() {
        let vars = file(
            "SET=v\nBLANK=\n\
             A=${UNSET:-d}\nB=${BLANK:-d}\nC=${BLANK-d}\nD=${SET:+r}\nE=${BLANK:+r}\nF=${BLANK+r}\n\
             G=${UNSET:-${SET}-x}\nH=${UNSET}\n",
        );
        assert_eq!(vars["A"], "d");
        assert_eq!(vars["B"], "d");
        assert_eq!(vars["C"], "");
        assert_eq!(vars["D"], "r");
        assert_eq!(vars["E"], "");
        assert_eq!(vars["F"], "r");
        assert_eq!(vars["G"], "v-x");
        assert_eq!(vars["H"], "");
    }

    #[test]
    fn a_required_variable_that_is_missing_is_an_error() {
        let outside = |_: &str| None;
        let error =
            parse_env_content("OK=1\nKEY=${API_KEY:?set it in .env}\n", &outside).unwrap_err();
        assert_eq!(error, "line 2: API_KEY: set it in .env");
        let error = parse_env_content("KEY=${API_KEY?}\n", &outside).unwrap_err();
        assert!(error.contains("API_KEY is required"), "{error}");
        let error = parse_env_content("KEY=${broken\n", &outside).unwrap_err();
        assert!(error.contains("no closing brace"), "{error}");
    }

    #[test]
    fn double_quotes_take_the_escapes_compose_takes() {
        let vars = file(
            "MULTI=\"a\\nb\\tc\"\nQUOTE=\"say \\\"hi\\\"\"\nRAW=a\\nb\nOTHER=\"C:\\\\path\\x\"\n",
        );
        assert_eq!(vars["MULTI"], "a\nb\tc");
        assert_eq!(vars["QUOTE"], "say \"hi\"");
        assert_eq!(vars["RAW"], "a\\nb");
        assert_eq!(vars["OTHER"], "C:\\path\\x");
    }

    #[test]
    fn hook_output_is_not_interpolated() {
        // A hook's stdout has been through a shell already; a `$` left in it
        // is part of the value — a password, say.
        let vars = parse_env_str("export TOKEN='a$b'\nSECRET=x${Y}z\n");
        assert_eq!(vars["SECRET"], "x${Y}z");
    }

    #[test]
    fn a_comment_after_the_value_is_not_part_of_it() {
        let value = |line: &str| parse_env_line(line).map(|(_, v)| v).unwrap();

        assert_eq!(value("DB_PASSWORD=secret # local only"), "secret");
        assert_eq!(value("DB_PORT=5432\t# default"), "5432");
        assert_eq!(value("NAME=\"my app\" # quoted, then a comment"), "my app");
        assert_eq!(value("NAME='my app'   # same in single quotes"), "my app");

        // A `#` with nothing before it to set it off is part of the value,
        // and inside quotes it always is.
        assert_eq!(value("COLOR=#ff0000"), "#ff0000");
        assert_eq!(value("TOKEN=abc#def"), "abc#def");
        assert_eq!(value("TITLE=\"issue #42\""), "issue #42");
        assert_eq!(value("TITLE=\"issue #42\" # really"), "issue #42");
        assert_eq!(value("EMPTY= # nothing set"), "");
    }

    #[test]
    fn container_variables_are_taken_as_they_are() {
        let env = parse_env_json_array(&serde_json::json!([
            "POSTGRES_PASSWORD=\"secret\"",
            "MOTTO= spaces kept # and this ",
            "URL=postgres://u:p@h/db?sslmode=disable",
            "EMPTY=",
            "no-equals-sign",
            42
        ]));
        assert_eq!(env["POSTGRES_PASSWORD"], "\"secret\"");
        assert_eq!(env["MOTTO"], " spaces kept # and this ");
        assert_eq!(env["URL"], "postgres://u:p@h/db?sslmode=disable");
        assert_eq!(env["EMPTY"], "");
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn plain_key_value() {
        let out = parse_env_str("FOO=bar\nBAZ=qux\n");
        assert_eq!(out["FOO"], "bar");
        assert_eq!(out["BAZ"], "qux");
    }

    #[test]
    fn export_prefix_stripped() {
        let out = parse_env_str("export AWS_ACCESS_KEY_ID=AKIA123\nexport AWS_SECRET=secret\n");
        assert_eq!(out["AWS_ACCESS_KEY_ID"], "AKIA123");
        assert_eq!(out["AWS_SECRET"], "secret");
    }

    #[test]
    fn quoted_values_stripped() {
        let out = parse_env_str("export TOKEN=\"abc123\"\nKEY='xyz'\n");
        assert_eq!(out["TOKEN"], "abc123");
        assert_eq!(out["KEY"], "xyz");
    }

    #[test]
    fn only_one_quote_pair_stripped() {
        // Nested quotes: only the outer pair is removed
        let out = parse_env_str("FOO=\"\"x\"\"\n");
        assert_eq!(out["FOO"], "\"x\"");
    }

    #[test]
    fn unbalanced_quotes_kept() {
        // Mismatched quote chars are not stripped
        let out = parse_env_str("FOO=\"abc'\n");
        assert_eq!(out["FOO"], "\"abc'");
    }

    #[test]
    fn single_quote_char_kept() {
        // A lone quote (length 1) is left as-is
        let out = parse_env_str("FOO=\"\n");
        assert_eq!(out["FOO"], "\"");
    }

    #[test]
    fn empty_value() {
        let out = parse_env_str("FOO=\n");
        assert_eq!(out["FOO"], "");
    }

    #[test]
    fn other_quote_kind_inside_kept() {
        let out = parse_env_str("FOO='don\"t'\n");
        assert_eq!(out["FOO"], "don\"t");
    }

    #[test]
    fn comments_and_blank_lines_ignored() {
        let out = parse_env_str("# comment\n\nFOO=bar\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out["FOO"], "bar");
    }

    #[test]
    fn value_with_equals_sign() {
        // Only the first '=' is the separator
        let out = parse_env_str("JDBC=jdbc:mysql://host/db?user=root\n");
        assert_eq!(out["JDBC"], "jdbc:mysql://host/db?user=root");
    }

    #[test]
    fn json_array_parsed() {
        let arr = serde_json::json!(["FOO=bar", "BAZ=qux", "invalid"]);
        let out = parse_env_json_array(&arr);
        assert_eq!(out["FOO"], "bar");
        assert_eq!(out["BAZ"], "qux");
        assert!(!out.contains_key("invalid"));
    }

    #[test]
    fn json_array_null_returns_empty() {
        let out = parse_env_json_array(&Value::Null);
        assert!(out.is_empty());
    }
}
