use koicore::parser::StringInputSource;
use koilang::{
    Command, DispatchResult, ExecutionSnapshot, KoiError, Result, Runtime, SourceId,
    SourceResolver, StepOutcome, TextInputSource, command, command_handler,
};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

/// Minimal zero-dependency single-threaded executor for testing runtime-agnostic futures.
struct NoopWaker;

impl Wake for NoopWaker {
    fn wake(self: Arc<Self>) {}
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::from(Arc::new(NoopWaker));
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => continue,
        }
    }
}

/// Future that yields `Poll::Pending` once before resolving, verifying real async suspension.
struct YieldOnce {
    polled: bool,
}

impl YieldOnce {
    fn new() -> Self {
        Self { polled: false }
    }
}

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.polled {
            Poll::Ready(())
        } else {
            self.polled = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

fn assert_send<T: Send>(_: &T) {}

#[derive(Debug, PartialEq, Eq)]
struct DialoguePrompt {
    speaker: String,
    text: String,
}

struct InteractiveEnv {
    log: Arc<Mutex<Vec<String>>>,
}

#[command_handler]
impl InteractiveEnv {
    #[command(name = "@start")]
    fn on_start(&mut self) {
        self.log.lock().unwrap().push("@start".into());
    }

    #[command(name = "@end")]
    fn on_end(&mut self) {
        self.log.lock().unwrap().push("@end".into());
    }

    #[command]
    fn say(&mut self, speaker: String, text: String, rt: &mut Runtime) -> DispatchResult {
        self.log
            .lock()
            .unwrap()
            .push(format!("say:{}:{}", speaker, text));
        rt.yield_value(DialoguePrompt { speaker, text })
    }

    #[command]
    fn consume_choice(&mut self, rt: &mut Runtime) {
        let choice = rt
            .take_resume_value()
            .and_then(|v| v.downcast::<String>().ok())
            .unwrap_or_else(|| "none".into());
        self.log.lock().unwrap().push(format!("choice:{}", choice));
    }

    #[command]
    fn note(&mut self, msg: String) {
        self.log.lock().unwrap().push(format!("note:{}", msg));
    }

    #[command]
    fn include(&mut self, path: String, rt: &mut Runtime) -> DispatchResult {
        rt.call(path)
    }
}

struct MemoryResolver {
    files: HashMap<String, String>,
}

impl MemoryResolver {
    fn new(entries: &[(&str, &str)]) -> Self {
        Self {
            files: entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }
}

impl SourceResolver for MemoryResolver {
    fn resolve_id(&self, target: &str, _current: Option<&SourceId>) -> Result<SourceId> {
        Ok(SourceId::Named(target.to_string()))
    }

    fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource + Send>> {
        let key = id
            .as_str()
            .ok_or_else(|| KoiError::runtime("anonymous source"))?;
        let content = self
            .files
            .get(key)
            .ok_or_else(|| KoiError::source_resolve(key, "not found"))?;
        Ok(Box::new(StringInputSource::new(content)))
    }
}

#[test]
fn test_runtime_and_async_futures_are_send() {
    let mut rt = Runtime::new();
    assert_send(&rt);
    let fut = rt.execute_str_async("#note \"ok\"");
    assert_send(&fut);
}

#[test]
fn test_step_yield_resume_with_and_lifecycle() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut rt = Runtime::new();
    rt.env_enter(Box::new(InteractiveEnv { log: log.clone() }));

    let script = r#"
#note "before"
#say "Alice" "Choose a door"
#consume_choice
#say "Bob" "Last line"
"#;

    rt.start_str(script).unwrap();
    assert!(rt.is_running());
    assert!(!rt.is_suspended());
    assert_eq!(*log.lock().unwrap(), vec!["@start"]);

    // Step 1: #note "before"
    assert!(rt.step().unwrap().is_stepped());
    assert_eq!(*log.lock().unwrap(), vec!["@start", "note:before"]);

    // Step 2: #say yields DialoguePrompt
    let prompt = rt
        .step()
        .unwrap()
        .into_yielded()
        .expect("expected yield")
        .downcast::<DialoguePrompt>()
        .unwrap();
    assert_eq!(
        prompt,
        DialoguePrompt {
            speaker: "Alice".into(),
            text: "Choose a door".into(),
        }
    );
    assert!(rt.is_suspended());

    // Resume with a choice value until the next yield
    let prompt2 = rt
        .resume_with("left".to_string())
        .unwrap()
        .into_yielded()
        .expect("expected second yield")
        .downcast::<DialoguePrompt>()
        .unwrap();
    assert_eq!(prompt2.speaker, "Bob");
    assert_eq!(prompt2.text, "Last line");

    // Resume to finish and verify @end fired
    assert!(rt.resume().unwrap().is_finished());
    assert!(!rt.is_running());
    assert!(!rt.is_suspended());
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "@start",
            "note:before",
            "say:Alice:Choose a door",
            "choice:left",
            "say:Bob:Last line",
            "@end",
        ]
    );
}

#[test]
fn test_blocking_execute_rejects_yield_and_cleans_up() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut rt = Runtime::new();
    rt.env_enter(Box::new(InteractiveEnv { log: log.clone() }));

    let err = rt.execute_str("#say \"Alice\" \"hi\"").unwrap_err();
    assert!(err.to_string().contains("yielded during execute()"));
    assert!(!rt.is_running());
    assert_eq!(*log.lock().unwrap(), vec!["@start", "say:Alice:hi", "@end"]);

    // Runtime is cleanly reusable afterward
    rt.execute_str("#note \"after\"").unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "@start",
            "say:Alice:hi",
            "@end",
            "@start",
            "note:after",
            "@end"
        ]
    );
}

#[test]
fn test_abort_mid_session_fires_end_and_resets() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut rt = Runtime::new();
    rt.env_enter(Box::new(InteractiveEnv { log: log.clone() }));

    rt.start_str("#say \"Alice\" \"pause\"\n#note \"never\"")
        .unwrap();
    assert!(rt.run_until_yield().unwrap().is_yielded());
    assert!(rt.is_running());

    rt.abort();
    assert!(!rt.is_running());
    assert!(!rt.is_suspended());
    assert_eq!(
        *log.lock().unwrap(),
        vec!["@start", "say:Alice:pause", "@end"]
    );
}

#[test]
fn test_multi_file_snapshot_and_restore_next_vs_current() {
    let files = [
        (
            "main.koi",
            "#note \"m1\"\n#include \"sub.koi\"\n#note \"m2\"\n",
        ),
        (
            "sub.koi",
            "#note \"s1\"\n#say \"Narrator\" \"checkpoint\"\n#note \"s2\"\n",
        ),
    ];

    // Run until yield inside sub.koi
    let log1 = Arc::new(Mutex::new(Vec::new()));
    let mut rt1 = Runtime::new();
    rt1.enable_cache();
    rt1.set_resolver(Box::new(MemoryResolver::new(&files)));
    rt1.env_enter(Box::new(InteractiveEnv { log: log1.clone() }));

    rt1.start_file("main.koi").unwrap();
    assert!(rt1.run_until_yield().unwrap().is_yielded());

    let snap_next: ExecutionSnapshot = rt1.snapshot().unwrap();
    let snap_cur: ExecutionSnapshot = rt1.snapshot_at_current().unwrap();
    assert_eq!(snap_next.frames.len(), 2);
    assert_eq!(snap_next.frames[0].source_id, "main.koi");
    assert_eq!(snap_next.frames[0].next_pos, 2);
    assert_eq!(snap_next.frames[1].source_id, "sub.koi");
    assert_eq!(snap_next.frames[1].next_pos, 2);
    assert_eq!(snap_cur.frames[1].next_pos, 1);

    // Restore snap_next in a brand-new Runtime: continues at #note "s2" -> returns to #note "m2"
    let log2 = Arc::new(Mutex::new(Vec::new()));
    let mut rt2 = Runtime::new();
    rt2.enable_cache();
    rt2.set_resolver(Box::new(MemoryResolver::new(&files)));
    rt2.env_enter(Box::new(InteractiveEnv { log: log2.clone() }));

    rt2.restore(&snap_next).unwrap();
    assert!(rt2.run_until_yield().unwrap().is_finished());
    assert_eq!(
        *log2.lock().unwrap(),
        vec!["@start", "note:s2", "note:m2", "@end"]
    );

    // Restore snap_cur in a brand-new Runtime: re-runs #say "Narrator" "checkpoint" first
    let log3 = Arc::new(Mutex::new(Vec::new()));
    let mut rt3 = Runtime::new();
    rt3.enable_cache();
    rt3.set_resolver(Box::new(MemoryResolver::new(&files)));
    rt3.env_enter(Box::new(InteractiveEnv { log: log3.clone() }));

    rt3.restore(&snap_cur).unwrap();
    let prompt = rt3
        .run_until_yield()
        .unwrap()
        .into_yielded()
        .unwrap()
        .downcast::<DialoguePrompt>()
        .unwrap();
    assert_eq!(prompt.text, "checkpoint");
    assert!(rt3.resume().unwrap().is_finished());
    assert_eq!(
        *log3.lock().unwrap(),
        vec![
            "@start",
            "say:Narrator:checkpoint",
            "note:s2",
            "note:m2",
            "@end"
        ]
    );
}

#[test]
fn test_snapshot_at_eof_and_anonymous_rejection() {
    // Anonymous source cannot be snapshotted
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut rt = Runtime::new();
    rt.enable_cache();
    rt.env_enter(Box::new(InteractiveEnv { log }));
    rt.start_str("#say \"A\" \"hi\"").unwrap();
    assert!(rt.run_until_yield().unwrap().is_yielded());
    let err = rt.snapshot().unwrap_err();
    assert!(err.to_string().contains("anonymous source"));
    rt.abort();

    // Yielding on the very last command in a named file can be snapshotted and restored to EOF
    let files = [("end.koi", "#say \"A\" \"final\"")];
    let log2 = Arc::new(Mutex::new(Vec::new()));
    let mut rt2 = Runtime::new();
    rt2.enable_cache();
    rt2.set_resolver(Box::new(MemoryResolver::new(&files)));
    rt2.env_enter(Box::new(InteractiveEnv { log: log2.clone() }));

    rt2.start_file("end.koi").unwrap();
    assert!(rt2.run_until_yield().unwrap().is_yielded());
    let snap = rt2.snapshot().unwrap();
    assert_eq!(snap.frames[0].next_pos, 1);

    let log3 = Arc::new(Mutex::new(Vec::new()));
    let mut rt3 = Runtime::new();
    rt3.enable_cache();
    rt3.set_resolver(Box::new(MemoryResolver::new(&files)));
    rt3.env_enter(Box::new(InteractiveEnv { log: log3.clone() }));

    rt3.restore(&snap).unwrap();
    assert!(rt3.step().unwrap().is_finished());
    assert_eq!(*log3.lock().unwrap(), vec!["@start", "@end"]);
}

struct AsyncMixedEnv {
    log: Arc<Mutex<Vec<String>>>,
}

#[command_handler]
impl AsyncMixedEnv {
    #[command(name = "@start")]
    async fn on_start(&mut self) {
        YieldOnce::new().await;
        self.log.lock().unwrap().push("async:@start".into());
    }

    #[command(name = "@end")]
    async fn on_end(&mut self) {
        YieldOnce::new().await;
        self.log.lock().unwrap().push("async:@end".into());
    }

    #[command]
    async fn fetch(&mut self, url: String, retries: Option<i64>) -> Result<()> {
        YieldOnce::new().await;
        self.log
            .lock()
            .unwrap()
            .push(format!("fetch:{}:{}", url, retries.unwrap_or(0)));
        Ok(())
    }

    #[command]
    async fn ask(&mut self, question: String, rt: &mut Runtime) -> DispatchResult {
        YieldOnce::new().await;
        self.log.lock().unwrap().push(format!("ask:{}", question));
        rt.yield_value(question)
    }

    #[command]
    fn sync_inside_async(&mut self, tag: &str) {
        self.log
            .lock()
            .unwrap()
            .push(format!("sync_in_async:{}", tag));
    }
}

struct PureSyncEnv {
    log: Arc<Mutex<Vec<String>>>,
}

#[command_handler]
impl PureSyncEnv {
    #[command]
    fn local(&mut self, msg: String) {
        self.log.lock().unwrap().push(format!("local:{}", msg));
    }
}

#[test]
fn test_async_handler_mixed_with_sync_env_and_async_middleware() {
    block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut rt = Runtime::new();
        rt.env_enter(Box::new(PureSyncEnv { log: log.clone() }));
        rt.env_enter_async(Box::new(AsyncMixedEnv { log: log.clone() }));

        let mw_log = log.clone();
        rt.add_async_middleware(move |runtime, cmd, next| {
            let mw_log = mw_log.clone();
            Box::pin(async move {
                mw_log
                    .lock()
                    .unwrap()
                    .push(format!("mw:before:{}", cmd.name()));
                YieldOnce::new().await;
                let res = if cmd.name() == "rewrite" {
                    let new_cmd = Command::new("local", cmd.params().to_vec());
                    next.run(runtime, &new_cmd).await
                } else {
                    next.run(runtime, cmd).await
                };
                mw_log
                    .lock()
                    .unwrap()
                    .push(format!("mw:after:{}", cmd.name()));
                res
            })
        });

        let script = r#"
#fetch "https://example.com" retries(3)
#sync_inside_async "fast"
#local "from_sync_env"
#rewrite "transformed"
"#;

        rt.execute_str_async(script).await.unwrap();

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "async:@start",
                "mw:before:fetch",
                "fetch:https://example.com:3",
                "mw:after:fetch",
                "mw:before:sync_inside_async",
                "sync_in_async:fast",
                "mw:after:sync_inside_async",
                "mw:before:local",
                "local:from_sync_env",
                "mw:after:local",
                "mw:before:rewrite",
                "local:transformed",
                "mw:after:rewrite",
                "async:@end",
            ]
        );
    });
}

#[test]
fn test_async_stepping_yield_and_resume() {
    block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut rt = Runtime::new();
        rt.env_enter_async(Box::new(AsyncMixedEnv { log: log.clone() }));

        rt.start_str_async("#ask \"Ready?\"\n#fetch \"/next\"")
            .await
            .unwrap();

        let outcome = rt.run_until_yield_async().await.unwrap();
        let q = outcome
            .into_yielded()
            .unwrap()
            .downcast::<String>()
            .unwrap();
        assert_eq!(q, "Ready?");
        assert!(rt.is_suspended());

        assert!(matches!(
            rt.resume_async().await.unwrap(),
            StepOutcome::Finished
        ));
        assert_eq!(
            *log.lock().unwrap(),
            vec!["async:@start", "ask:Ready?", "fetch:/next:0", "async:@end"]
        );
    });
}

#[test]
fn test_sync_mode_skips_unrelated_async_env_and_rejects_async_command() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut rt = Runtime::new();
    rt.env_enter(Box::new(PureSyncEnv { log: log.clone() }));
    rt.env_enter_async(Box::new(AsyncMixedEnv { log: log.clone() }));

    // Sync command `#local` skips AsyncMixedEnv via `can_handle` and runs on PureSyncEnv!
    rt.execute_str("#local \"ok\"").unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["local:ok"]);

    // Async command `#fetch` in sync mode produces a clear error
    let err = rt.execute_str("#fetch \"/api\"").unwrap_err();
    assert!(err.to_string().contains("cannot run in synchronous mode"));
}
