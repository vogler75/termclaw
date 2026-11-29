# Module porting brief (for parallel port agents)

Goal: port one Electron main-process module (`../src/main/*.js`) to Rust so it behaves exactly like the
original. The renderer (`../src/renderer/*`) is reused unchanged and calls the same API method names with the
same positional args and expects the same JSON results and events.

## Rules
- Edit ONLY files inside your own crate `crates/termclaw-<name>/` (its `Cargo.toml` deps too). Never edit
  `crates/termclaw-core`, other crates, the workspace `Cargo.toml`, or anything outside `termclaw-rs/`.
  If you need something from core that is missing, implement a local helper in your crate and mention it in
  your final report.
- Do not commit, do not touch git, GitHub Actions or tags. UI/error texts in English, same wording as the JS.
- Never print secret values in tests or logs.
- Test with `cargo test -p termclaw-<name>` (the target dir is shared; builds may wait on a lock, that's fine).
  Finish with zero warnings in your crate (`cargo clippy` not required).

## Core API you build on (`crates/termclaw-core/src`, read these files)
- `core.rs`: `Core` (`Arc<Core>`): `core.store()` (MutexGuard<Store>; `store.data` is the config `Value`,
  `store.save()` persists, `get_project`, `get_session_project`, `get_host`, `settings()` …), `core.send(channel, payload)`
  (event to UI, = JS `send`), `core.audit(source, action, detail)`, `core.notify(title, body, on_click)`,
  `core.ext::<T>(init)` (module state singleton), `core.on(hook, f)` / `core.fire(hook, payload)` (cross-module
  hooks), `core.state_part(key, f)` (adds a key to `getState`), `core.platform` (dialogs, open_external …),
  `core.data_dir`, `core.stored_password(key)`.
- `api.rs`: `Registry` with `reg.sync(name, |core, args| …)`, `reg.blocking(name, …)` (runs on the blocking pool;
  use for anything that spawns processes or does file IO synchronously) and `reg.r#async(name, |core, args| async move {…})`.
  `Args` gives positional args: `args.str(0)`, `args.bool(1)`, `args.obj(2)`, `args.value(i)`. Return
  `Ok(Value)`; `Err(String)` becomes a rejected promise with that message (= JS `throw new Error(msg)`).
  `dispatch(&core, "method", vec![…])` calls any method (use it in tests).
- `connect.rs`: full port of `connect.js` (`build_remote_exec`, `shq`, `posix_dir`, `project_dir`, `windows_target`,
  `windows_only_terminal`, `resolve_target`, `ssh_base_args`, `ssh_dest`, `batch_opts`, `auth_env`, `SSH_BIN`, `Spec`).
  `Spec.env` is the extra env (JS `specEnv(spec)` = `{...process.env, ...spec.env}` is what `Spec::command()` does).
- `proc.rs`: `proc::run(&spec, stdin, timeout_ms).await -> Output{code,out,err,timed_out}`, `run_blocking`, `run_bytes`,
  `no_window`. For long-running children (polling loops, log streams) use `spec.tokio_command()` directly.
- `util.rs`: JS value semantics (`truthy`, `get`, `s`, `or`, `js_string`, `js_number`, `num_or`, `spread`, `now_ms`, `uid`).
- `store.rs`: `HOSTS_PROJECT_ID`, normalize functions.

## Your crate
Expose `pub fn register(core: &Arc<Core>, reg: &mut Registry)` in `src/lib.rs`. In it: register every API
method that `../src/main/main.js` exposes for your module (find them in the `const api = { … }` object, port the
glue there too, e.g. audit entries in `gitAction`), subscribe to hooks, and wire events (`core.send`) exactly like
`setup()` in main.js does for your module (e.g. `docker.on('update', …) → send('docker:update', …)`).
Hooks already fired by core's base API (`api.rs`) that you may need to subscribe to:
`"docker:reset"`, `"monitor:reset"`, `"git:reset"` (payload: project id string), `"project:deleting"` (id),
`"host:saved"`, `"settings:changed"`, `"config:imported"`, `"shutdown"`.
Background tasks: spawn on tokio (`tokio::spawn`); `register` runs inside a tokio runtime in the app but may
not in your unit tests, so start loops lazily (on first API call / watch) or use `tokio::runtime::Handle::try_current()`.

Port the JS unit tests that cover your module (`../test/*.test.js`) as Rust tests where they test pure logic
(parsers, command builders). Tests: `std::env::set_var("TERMCLAW_SECRETS", "plain")`, temp data dir,
`Core::new(dir, Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[your_crate::register])`.

Final report (short): API methods ported, events/hooks wired, anything left out or deviating, helpers you
wished were in core.
