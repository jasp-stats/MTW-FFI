//! CSV emission with `repr(float)`-style number formatting.
//!
//! The demo CLI's byte-level CSV contract requires:
//!
//! 1. **Float canonicalization** — the shortest round-trip decimal form,
//!    rendered with Python `repr(float)` semantics: integral floats keep
//!    `.0` (`2.0`), exponent form `d.ddde±XX` (≥ 2 exponent digits) when the
//!    decimal exponent ≤ -4 or > 16 (`1e-05`, `1e+16`), `nan`/`inf`/`-inf`.
//!    Rust's `{:e}` gives the shortest mantissa; [`python_repr`] re-renders it
//!    per Python's rules.
//!
//! 2. **CSV quoting** — the Python 3.12 `csv.writer` dialect with
//!    `lineterminator="\n"`: QUOTE_MINIMAL, quotechar `"`,
//!    doubled inside; a field is quoted iff it contains `,`, `"`, `\r` or
//!    `\n` (3.12 quotes the CR/LF characters regardless of the lineterminator),
//!    and a row consisting of a single empty field is emitted as `""` (to
//!    avoid a blank line).

/// Format an f64 exactly like Python `repr(float)`.
pub fn python_repr(v: f64) -> String {
    use std::fmt::Write as _;
    if v.is_nan() {
        return "nan".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let neg = v.is_sign_negative();
    let a = v.abs();
    if a == 0.0 {
        // Python: repr(0.0) = "0.0", repr(-0.0) = "-0.0"
        return if neg { "-0.0".into() } else { "0.0".into() };
    }
    // Shortest round-trip digits + decimal exponent via Rust's LowerExp.
    let e = format!("{a:e}"); // e.g. "1.202599976e3", "5e-324"
    let (mant, exp) = e.split_once('e').expect("LowerExp always contains 'e'");
    let exp: i32 = exp.parse().expect("exponent is an integer");
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let n = digits.len() as i32;
    let decpt = exp + 1; // value = 0.d1d2.. x 10^decpt

    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if decpt <= -4 || decpt > 16 {
        // exponential: d1[.d2..]e±XX (exponent ≥ 2 digits, always signed)
        out.push_str(&digits[..1]);
        if n > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let e2 = decpt - 1;
        if e2 < 0 {
            out.push('-');
        } else {
            out.push('+');
        }
        let mag = e2.abs();
        if mag < 10 {
            out.push('0');
        }
        let _ = write!(out, "{mag}");
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..-decpt {
            out.push('0');
        }
        out.push_str(digits);
    } else if decpt >= n {
        out.push_str(digits);
        for _ in 0..decpt - n {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

/// Quote a single CSV field per the Python 3.12 `csv.writer` QUOTE_MINIMAL
/// dialect with `lineterminator="\n"` (see module docs).
pub fn csv_field(s: &str) -> String {
    let needs = s
        .bytes()
        .any(|b| b == b',' || b == b'"' || b == b'\n' || b == b'\r');
    if !needs {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Write one CSV row (already a list of string fields) as a line.
pub fn csv_row(fields: &[String]) -> String {
    // Python: a row consisting of a single empty field is written as `""`.
    if fields.len() == 1 && fields[0].is_empty() {
        return "\"\"\n".to_string();
    }
    let mut line = String::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        line.push_str(&csv_field(f));
    }
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_repr_basics() {
        assert_eq!(python_repr(2.0), "2.0");
        assert_eq!(python_repr(-0.0), "-0.0");
        assert_eq!(python_repr(0.0), "0.0");
        assert_eq!(python_repr(1202.599976), "1202.599976");
        assert_eq!(python_repr(1e16), "1e+16");
        assert_eq!(python_repr(9999999999999998.0), "9999999999999998.0");
        assert_eq!(python_repr(0.0001), "0.0001");
        assert_eq!(python_repr(0.00001), "1e-05");
        assert_eq!(python_repr(1.5e-5), "1.5e-05");
        assert_eq!(python_repr(1e30), "1e+30");
        assert_eq!(python_repr(f64::NAN), "nan");
        assert_eq!(python_repr(f64::INFINITY), "inf");
        assert_eq!(python_repr(f64::NEG_INFINITY), "-inf");
        assert_eq!(python_repr(-7.25), "-7.25");
        assert_eq!(python_repr(1e-323), "1e-323");
        assert_eq!(python_repr(5e-324), "5e-324");
    }

    #[test]
    fn csv_quoting() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_field("a\nb"), "\"a\nb\"");
        assert_eq!(csv_field("a\rb"), "\"a\rb\"");
        assert_eq!(csv_field(""), "");
        // Python 3.12 writerow semantics
        assert_eq!(csv_row(&["".to_string()]), "\"\"\n");
        assert_eq!(csv_row(&["".to_string(), "".to_string()]), ",\n");
        assert_eq!(csv_row(&["a".to_string(), "".to_string()]), "a,\n");
    }
}
