//! Pure helpers: token normalization, usage computation and message flattening
//! (`normalizeTokens`, `computeUsage`, `simplifyMessages`, `messagesToText`).
use serde_json::{json, Map, Value};
use termclaw_core::util::{get, js_number, js_string, num, or, truthy};

/// Flat token counts of one OpenCode v2 token object.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tokens {
    pub input: f64,
    pub output: f64,
    pub reasoning: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
}

impl Tokens {
    /// JSON shape of the JS result: `{input, output, reasoning, cacheRead, cacheWrite, total}`.
    pub fn to_value(&self) -> Value {
        json!({
            "input": num(self.input),
            "output": num(self.output),
            "reasoning": num(self.reasoning),
            "cacheRead": num(self.cache_read),
            "cacheWrite": num(self.cache_write),
            "total": num(self.total),
        })
    }
}

/// `Number(x) || 0`.
fn n0(v: &Value) -> f64 {
    match js_number(v) {
        Some(f) if !f.is_nan() => f,
        _ => 0.0,
    }
}

/// Normalize an OpenCode v2 token object (`{input, output, reasoning, cache: {read, write}}`) to flat
/// numbers. Returns `None` for non-objects (JS `null`).
pub fn normalize_tokens(t: &Value) -> Option<Tokens> {
    if !matches!(t, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    let cache = get(t, "cache");
    let input = n0(get(t, "input"));
    let output = n0(get(t, "output"));
    let reasoning = n0(get(t, "reasoning"));
    let cr = if truthy(cache) { get(cache, "read") } else { cache };
    let cw = if truthy(cache) { get(cache, "write") } else { cache };
    let cache_read = n0(or(cr, get(t, "cacheRead")));
    let cache_write = n0(or(cw, get(t, "cacheWrite")));
    let mut total = n0(get(t, "total"));
    if total == 0.0 {
        total = input + output + reasoning + cache_read + cache_write;
    }
    Some(Tokens { input, output, reasoning, cache_read, cache_write, total })
}

/// [`normalize_tokens`] as JSON (`null` for non-objects).
pub fn normalize_tokens_value(t: &Value) -> Value {
    normalize_tokens(t).map(|t| t.to_value()).unwrap_or(Value::Null)
}

/// Compute live context window + cumulative session token/cost usage from raw OpenCode messages
/// (`raw_msgs`, a JSON array) and the session info (`session_info`, `Null` if unknown).
/// Returns `None` when there is nothing to report (JS `null`).
pub fn compute_usage(raw_msgs: &Value, session_info: &Value, context_limit: f64) -> Option<Value> {
    let (mut input, mut output, mut reasoning, mut cache_read, mut cache_write, mut total) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let mut cost = 0.0;
    let mut has_cost = false;
    let mut turns = 0i64;
    let mut last_used = 0.0;
    let mut last_time = -1.0;

    for m in raw_msgs.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        if get(m, "type").as_str() != Some("assistant") {
            continue;
        }
        if let Some(tok) = normalize_tokens(get(m, "tokens")) {
            if tok.total > 0.0 {
                turns += 1;
                input += tok.input;
                output += tok.output;
                reasoning += tok.reasoning;
                cache_read += tok.cache_read;
                cache_write += tok.cache_write;
                total += tok.total;
                let time = get(m, "time");
                let t = if truthy(time) { n0(or(get(time, "completed"), get(time, "created"))) } else { 0.0 };
                if t >= last_time {
                    last_time = t;
                    last_used = tok.input + tok.cache_read + tok.cache_write + tok.output + tok.reasoning;
                }
            }
        }
        if let Some(c) = get(m, "cost").as_f64() {
            cost += c;
            has_cost = true;
        }
    }

    // Fallback to session-level aggregate when messages don't include per-step token stats yet.
    let sess_tok = if truthy(session_info) { normalize_tokens(get(session_info, "tokens")) } else { None };
    if total == 0.0 {
        if let Some(st) = sess_tok.filter(|t| t.total > 0.0) {
            input = st.input;
            output = st.output;
            reasoning = st.reasoning;
            cache_read = st.cache_read;
            cache_write = st.cache_write;
            total = st.total;
            if last_used == 0.0 {
                last_used = st.input + st.cache_read + st.cache_write;
            }
        }
    }
    if !has_cost && truthy(session_info) {
        if let Some(c) = get(session_info, "cost").as_f64() {
            cost = c;
            has_cost = true;
        }
    }

    if total == 0.0 && last_used == 0.0 && !has_cost {
        return None;
    }
    let mut out = json!({
        "used": num(last_used),
        "size": num(if context_limit.is_nan() { 0.0 } else { context_limit }),
        "inputTokens": num(input),
        "outputTokens": num(output),
        "reasoningTokens": num(reasoning),
        "cacheReadTokens": num(cache_read),
        "cacheWriteTokens": num(cache_write),
        "totalTokens": num(total),
        "turns": turns,
    });
    if has_cost {
        out["cost"] = json!({ "amount": num(cost), "currency": "USD" });
    }
    Some(out)
}

/// Copies `src[key]` into `dst[key]` when the key exists (JS keeps explicit nulls, drops undefined).
fn put_opt(dst: &mut Map<String, Value>, key: &str, v: Option<&Value>) {
    if let Some(v) = v {
        dst.insert(key.into(), v.clone());
    }
}

/// `m.time && m.time.created` (None = undefined).
fn created(m: &Value) -> Option<Value> {
    match m.get("time") {
        None => None,
        Some(t) if truthy(t) => t.get("created").cloned(),
        Some(t) => Some(t.clone()),
    }
}

/// `${x}` in a JS template literal (`undefined` for missing values).
fn tmpl(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(v) => js_string(v),
    }
}

/// `[a, b].join(sep)` where null/undefined become empty strings.
fn join_js(items: &[&Value], sep: &str) -> String {
    items
        .iter()
        .map(|v| if v.is_null() { String::new() } else { js_string(v) })
        .collect::<Vec<_>>()
        .join(sep)
}

/// `s.slice(0, n)` (by characters).
fn cut(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

fn simplify_tool(c: &Value) -> Value {
    let st = get(c, "state");
    let meta = get(st, "metadata");
    let status = get(st, "status");
    let result = match status.as_str() {
        Some("completed") => {
            let content = get(st, "content");
            let texts: Vec<&Value> = content
                .as_array()
                .map(|a| a.iter().map(|x| or(get(x, "text"), &Value::Null)).collect())
                .unwrap_or_default();
            join_js(&texts, "\n")
        }
        Some("error") => {
            let e = get(st, "error");
            if truthy(e) {
                let msg = get(e, "message");
                if truthy(msg) {
                    js_string(msg)
                } else {
                    serde_json::to_string(e).unwrap_or_default()
                }
            } else {
                "error".into()
            }
        }
        Some("running") if get(meta, "output").is_string() => get(meta, "output").as_str().unwrap_or("").to_string(),
        _ => String::new(),
    };
    let diff = match get(meta, "diff").as_str() {
        Some(d) if !d.is_empty() => cut(d, 12000),
        _ => String::new(),
    };
    let mut t = Map::new();
    put_opt(&mut t, "id", c.get("id"));
    put_opt(&mut t, "name", c.get("name"));
    put_opt(&mut t, "status", st.get("status"));
    put_opt(&mut t, "input", st.get("input"));
    t.insert("result".into(), Value::String(cut(&result, 4000)));
    if !diff.is_empty() {
        let input = get(st, "input");
        let path = if truthy(input) {
            or(or(get(input, "filePath"), get(input, "file_path")), get(input, "path"))
        } else {
            input
        };
        let path = if truthy(path) { path.clone() } else { Value::String(String::new()) };
        t.insert("diffs".into(), json!([{ "path": path, "unified": diff }]));
    }
    let time = get(c, "time");
    if truthy(time) {
        let started = or(get(time, "ran"), get(time, "created"));
        if truthy(started) {
            t.insert("startedAt".into(), started.clone());
        }
        let completed = get(time, "completed");
        if truthy(completed) {
            t.insert("completedAt".into(), completed.clone());
        }
    }
    Value::Object(t)
}

fn simplify_assistant(m: &Value) -> Value {
    let mut parts: Vec<&Value> = Vec::new();
    let mut thoughts: Vec<String> = Vec::new();
    let mut tools: Vec<Value> = Vec::new();
    for c in get(m, "content").as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        match get(c, "type").as_str() {
            Some("text") => parts.push(get(c, "text")),
            Some("reasoning") => {
                if truthy(get(c, "text")) {
                    thoughts.push(js_string(get(c, "text")));
                }
            }
            Some("tool") => tools.push(simplify_tool(c)),
            _ => {}
        }
    }
    let mut o = Map::new();
    put_opt(&mut o, "id", m.get("id"));
    o.insert("role".into(), "assistant".into());
    o.insert("text".into(), Value::String(join_js(&parts, "\n")));
    if !thoughts.is_empty() {
        o.insert("thought".into(), Value::String(thoughts.join("\n")));
    }
    o.insert("tools".into(), Value::Array(tools));
    put_opt(&mut o, "time", created(m).as_ref());
    let time = get(m, "time");
    o.insert("done".into(), Value::Bool(truthy(time) && truthy(get(time, "completed"))));
    match m.get("error") {
        None => {}
        Some(e) if !truthy(e) => {
            o.insert("error".into(), e.clone());
        }
        Some(e) => {
            let msg = get(e, "message");
            let v = if truthy(msg) {
                msg.clone()
            } else if e.is_object() {
                Value::String("[object Object]".into())
            } else {
                Value::String(js_string(e))
            };
            o.insert("error".into(), v);
        }
    }
    if truthy(get(m, "retry")) {
        o.insert("retry".into(), get(m, "retry").clone());
    }
    if truthy(get(m, "tokens")) {
        o.insert("tokens".into(), normalize_tokens_value(get(m, "tokens")));
    }
    if get(m, "cost").is_number() {
        o.insert("cost".into(), get(m, "cost").clone());
    }
    Value::Object(o)
}

/// Flatten raw OpenCode messages (a JSON array, newest first as the API lists them) into simple
/// `{id, role, text, thought?, tools, time, done, ...}` entries, oldest first. Used by the agent UI,
/// the MCP server and orchestrator events.
pub fn simplify_messages(msgs: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in msgs.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        let ty = get(m, "type").as_str().unwrap_or("");
        let mut o = Map::new();
        match ty {
            "user" => {
                put_opt(&mut o, "id", m.get("id"));
                o.insert("role".into(), "user".into());
                let payload = get(m, "payload");
                let ptext = if truthy(payload) { get(payload, "text") } else { payload };
                let text = or(or(get(m, "text"), ptext), &Value::Null);
                o.insert("text".into(), if truthy(text) { text.clone() } else { Value::String(String::new()) });
                put_opt(&mut o, "time", created(m).as_ref());
            }
            "assistant" => {
                out.push(simplify_assistant(m));
                continue;
            }
            "compaction" => {
                put_opt(&mut o, "id", m.get("id"));
                o.insert("role".into(), "system".into());
                o.insert("compaction".into(), Value::Bool(true));
                let running = get(m, "status").as_str() == Some("running");
                let text = if truthy(get(m, "summary")) {
                    format!("Context compacted:\n{}", js_string(get(m, "summary")))
                } else if running {
                    "Compacting context…".into()
                } else {
                    "Context compacted".into()
                };
                o.insert("text".into(), Value::String(text));
                put_opt(&mut o, "time", created(m).as_ref());
                o.insert("done".into(), Value::Bool(!running));
            }
            "synthetic" | "system" => {
                put_opt(&mut o, "id", m.get("id"));
                o.insert("role".into(), "system".into());
                let t = get(m, "text");
                o.insert("text".into(), if truthy(t) { t.clone() } else { Value::String(String::new()) });
                put_opt(&mut o, "time", created(m).as_ref());
            }
            "shell" => {
                put_opt(&mut o, "id", m.get("id"));
                o.insert("role".into(), "shell".into());
                let output = get(m, "output");
                let oo = if truthy(output) { get(output, "output") } else { output };
                let oo = if truthy(oo) { js_string(oo) } else { String::new() };
                o.insert("text".into(), Value::String(format!("$ {}\n{}", tmpl(m.get("command")), oo)));
                put_opt(&mut o, "time", created(m).as_ref());
            }
            "idle" => {
                put_opt(&mut o, "id", m.get("id"));
                o.insert("role".into(), "idle".into());
                put_opt(&mut o, "outcome", m.get("outcome"));
                put_opt(&mut o, "time", created(m).as_ref());
            }
            _ => continue,
        }
        out.push(Value::Object(o));
    }
    // The API lists newest first; present oldest first.
    let key = |v: &Value| {
        let t = get(v, "time");
        if truthy(t) {
            js_number(t).unwrap_or(f64::NAN)
        } else {
            0.0
        }
    };
    out.sort_by(|a, b| key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal));
    out
}

/// Render the last `n` simplified messages (idle markers excluded) as plain text (JS default `n` = 20).
pub fn messages_to_text(simple: &[Value], n: usize) -> String {
    let list: Vec<&Value> = simple.iter().filter(|m| get(m, "role").as_str() != Some("idle")).collect();
    // JS `slice(-n)`: `slice(-0)` keeps everything.
    let start = if n == 0 { 0 } else { list.len().saturating_sub(n) };
    list[start..]
        .iter()
        .map(|m| {
            let text = get(m, "text");
            let mut s = format!("[{}] {}", tmpl(m.get("role")), if truthy(text) { js_string(text) } else { String::new() });
            for t in get(m, "tools").as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                s.push_str(&format!("\n  (tool {}: {})", tmpl(t.get("name")), tmpl(t.get("status"))));
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
