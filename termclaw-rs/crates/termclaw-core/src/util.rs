//! Small helpers that reproduce JavaScript value semantics on `serde_json::Value`, so the
//! ported modules behave exactly like their Electron originals (`||`, `{...a, ...b}`, `Number(x)`).
use serde_json::{Map, Value};

/// JavaScript truthiness.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `v.key` on any value (undefined → Null).
pub fn get<'a>(v: &'a Value, key: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    v.get(key).unwrap_or(&NULL)
}

/// `a || b` for values.
pub fn or<'a>(a: &'a Value, b: &'a Value) -> &'a Value {
    if truthy(a) {
        a
    } else {
        b
    }
}

/// String value of `v.key` when it is a non-empty string, else `""` (like `v.key || ''`).
pub fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    match v.get(key) {
        Some(Value::String(s)) => s,
        _ => "",
    }
}

/// `String(x)` for display purposes.
pub fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    return format!("{}", f as i64);
                }
            }
            n.to_string()
        }
        other => other.to_string(),
    }
}

/// `Number(x)` (NaN → None).
pub fn js_number(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok()
            }
        }
        Value::Array(a) if a.is_empty() => Some(0.0),
        Value::Array(a) if a.len() == 1 => js_number(&a[0]),
        _ => None,
    }
}

/// `Number(x) || dflt` as a JSON number (integers stay integers).
pub fn num_or(v: &Value, dflt: i64) -> Value {
    match js_number(v) {
        Some(f) if f != 0.0 && !f.is_nan() => num(f),
        _ => Value::from(dflt),
    }
}

/// f64 → JSON number, integral values as integers.
pub fn num(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9.0e15 {
        Value::from(f as i64)
    } else {
        Value::from(f)
    }
}

/// `{...a, ...b}`: shallow merge; `b` may be anything (non-objects add nothing, like JS spread of null).
pub fn spread(a: &Value, b: &Value) -> Value {
    let mut out = a.as_object().cloned().unwrap_or_default();
    if let Value::Object(m) = b {
        for (k, v) in m {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// `{...a, ...(b || {})}`: same as [`spread`] (falsy `b` adds nothing).
pub fn spread_or_empty(a: &Value, b: &Value) -> Value {
    spread(a, b)
}

pub fn obj() -> Map<String, Value> {
    Map::new()
}

/// Current time in ms since the epoch (`Date.now()`).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `crypto.randomUUID()`.
pub fn uid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// `crypto.randomBytes(n).toString('hex')`.
pub fn random_hex(n: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// `JSON.stringify(v, null, 2)`.
pub fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".into())
}

/// Locale-ish compare used by `localeCompare(…, { sensitivity: 'base', numeric: true })`:
/// case-insensitive, digit runs compared numerically.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let fold = |s: &str| -> Vec<char> {
        s.chars()
            .flat_map(|c| c.to_lowercase())
            .map(strip_accent)
            .collect()
    };
    let (a, b) = (fold(a), fold(b));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let si = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let na: String = a[si..i].iter().collect::<String>().trim_start_matches('0').into();
            let nb: String = b[sj..j].iter().collect::<String>().trim_start_matches('0').into();
            let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(&nb));
            if o != Ordering::Equal {
                return o;
            }
        } else {
            // punctuation sorts before letters/digits as in ICU
            let ka = (a[i].is_alphanumeric(), a[i]);
            let kb = (b[j].is_alphanumeric(), b[j]);
            let o = ka.cmp(&kb);
            if o != Ordering::Equal {
                return o;
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

fn strip_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'ý' | 'ÿ' => 'y',
        c => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn truthiness_and_numbers() {
        assert!(!truthy(&json!("")));
        assert!(!truthy(&json!(0)));
        assert!(truthy(&json!([])));
        assert_eq!(num_or(&json!("2222"), 22), json!(2222));
        assert_eq!(num_or(&json!("x"), 22), json!(22));
        assert_eq!(num_or(&json!(null), 22), json!(22));
        assert_eq!(js_string(&json!(3.0)), "3");
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["b10", "B2", "a", "Ä1"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["a", "Ä1", "B2", "b10"]);
    }
}
