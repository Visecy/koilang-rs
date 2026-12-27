use koicore::command::Parameter;
use koicore::parser::StringInputSource;
use koilang::{
    Command, DispatchResult, EntryPoint, KoiError, Result, Runtime, SourceId, SourceResolver,
    SourceTarget, TextInputSource, Value, command, command_handler,
};
use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

/// Helper label extractor: `#label "name"` -> `Some("name")`.
fn label_extractor(cmd: &Command) -> Option<String> {
    if cmd.name() == "label"
        && let Some(Parameter::Basic(Value::String(s))) = cmd.params().first()
    {
        return Some(s.clone());
    }
    None
}

type ScriptEnvHandles = (
    ScriptEnv,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<i64>>,
    Arc<Mutex<usize>>,
    Arc<Mutex<usize>>,
);

struct ScriptEnv {
    log: Arc<Mutex<Vec<String>>>,
    counter: Arc<Mutex<i64>>,
    starts: Arc<Mutex<usize>>,
    ends: Arc<Mutex<usize>>,
}

impl ScriptEnv {
    fn new() -> ScriptEnvHandles {
        let log = Arc::new(Mutex::new(Vec::new()));
        let counter = Arc::new(Mutex::new(0));
        let starts = Arc::new(Mutex::new(0));
        let ends = Arc::new(Mutex::new(0));
        (
            Self {
                log: log.clone(),
                counter: counter.clone(),
                starts: starts.clone(),
                ends: ends.clone(),
            },
            log,
            counter,
            starts,
            ends,
        )
    }
}

#[command_handler]
impl ScriptEnv {
    #[command(name = "@start")]
    fn on_start(&mut self) {
        *self.starts.lock().unwrap() += 1;
    }

    #[command(name = "@end")]
    fn on_end(&mut self) {
        *self.ends.lock().unwrap() += 1;
    }

    #[command]
    fn emit(&mut self, msg: String) {
        self.log.lock().unwrap().push(msg);
    }

    #[command]
    fn include(&mut self, rt: &mut Runtime, path: String) -> DispatchResult {
        rt.call(path)
    }

    #[command]
    fn call_label(&mut self, rt: &mut Runtime, path: String, label: String) -> DispatchResult {
        rt.call_at(path, EntryPoint::Label(label))
    }

    #[command]
    fn call_local(&mut self, rt: &mut Runtime, label: String) -> DispatchResult {
        rt.call_at(SourceTarget::Current, EntryPoint::Label(label))
    }

    #[command]
    fn call_pos(&mut self, rt: &mut Runtime, path: String, pos: i64) -> DispatchResult {
        rt.call_at(path, EntryPoint::Position(pos as usize))
    }

    #[command]
    fn switch_file(&mut self, rt: &mut Runtime, path: String) -> DispatchResult {
        rt.jump(path, EntryPoint::Start)
    }

    #[command]
    fn goto_file(&mut self, rt: &mut Runtime, path: String, label: String) -> DispatchResult {
        rt.jump(path, EntryPoint::Label(label))
    }

    #[command]
    fn goto(&mut self, rt: &mut Runtime, label: String) -> DispatchResult {
        rt.jump_to_label(&label)
    }

    #[command]
    fn jump_pos(&mut self, rt: &mut Runtime, pos: i64) -> DispatchResult {
        rt.jump_to_position(pos as usize)
    }

    #[command(name = "return")]
    fn on_return(&mut self, rt: &mut Runtime) -> DispatchResult {
        rt.ret()
    }

    #[command]
    fn label(&mut self, rt: &mut Runtime, name: String) -> Result<()> {
        if rt.is_cache_enabled() {
            rt.register_label(&name, None)?;
        }
        Ok(())
    }

    #[command]
    fn enable_cache(&mut self, rt: &mut Runtime) {
        rt.enable_cache();
    }

    #[command]
    fn disable_cache(&mut self, rt: &mut Runtime) {
        rt.disable_cache();
    }

    #[command]
    fn dec_and_recurse(&mut self, rt: &mut Runtime, label: String) -> DispatchResult {
        let mut c = self.counter.lock().unwrap();
        let current = *c;
        self.log.lock().unwrap().push(format!("n={}", current));
        if current > 0 {
            *c -= 1;
            drop(c);
            rt.call_at(SourceTarget::Current, EntryPoint::Label(label))
        } else {
            DispatchResult::Continue
        }
    }

    #[command]
    fn call_inline(&mut self, rt: &mut Runtime, content: String) -> DispatchResult {
        rt.call(SourceTarget::direct_named(
            StringInputSource::new(&content),
            "<inline>",
        ))
    }

    #[command]
    fn probe_marker(&mut self, rt: &mut Runtime) -> DispatchResult {
        rt.probe_until(|cmd, _| cmd.name() == "marker")
    }

    #[command]
    fn marker(&mut self) {
        self.log.lock().unwrap().push("marker".to_string());
    }

    #[command]
    fn push_extra_env(&mut self, rt: &mut Runtime) {
        let log = self.log.clone();
        rt.env_enter(Box::new(ExtraEnv { log }));
    }
}

struct ExtraEnv {
    log: Arc<Mutex<Vec<String>>>,
}

#[command_handler]
impl ExtraEnv {
    #[command]
    fn extra(&mut self) {
        self.log.lock().unwrap().push("extra_env".to_string());
    }
}

struct CountingMemoryResolver {
    files: HashMap<String, String>,
    open_counts: Arc<Mutex<HashMap<String, usize>>>,
}

impl CountingMemoryResolver {
    fn new(files: HashMap<String, String>) -> (Self, Arc<Mutex<HashMap<String, usize>>>) {
        let open_counts = Arc::new(Mutex::new(HashMap::new()));
        (
            Self {
                files,
                open_counts: open_counts.clone(),
            },
            open_counts,
        )
    }
}

impl SourceResolver for CountingMemoryResolver {
    fn resolve_id(&self, target: &str, _current: Option<&SourceId>) -> Result<SourceId> {
        Ok(SourceId::Named(target.to_string()))
    }

    fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource + Send>> {
        let key = id
            .as_str()
            .ok_or_else(|| KoiError::source_resolve(id.to_string(), "anonymous id"))?;
        let content = self
            .files
            .get(key)
            .ok_or_else(|| KoiError::source_resolve(key, "not found in memory resolver"))?;
        *self
            .open_counts
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_insert(0) += 1;
        Ok(Box::new(StringInputSource::new(content)))
    }
}

#[test]
fn test_streaming_nested_include_and_relative_paths() {
    let dir = tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();

    fs::write(
        dir.path().join("a.koi"),
        "#emit \"a1\"\n#include \"sub/b.koi\"\n#emit \"a2\"\n",
    )
    .unwrap();
    fs::write(
        sub.join("b.koi"),
        "#emit \"b1\"\n#include \"c.koi\"\n#emit \"b2\"\n",
    )
    .unwrap();
    fs::write(sub.join("c.koi"), "#emit \"c1\"\n").unwrap();

    let mut rt = Runtime::new();
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));
    assert!(!rt.is_cache_enabled());

    rt.execute_file(dir.path().join("a.koi")).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["a1", "b1", "c1", "b2", "a2"]);
}

#[test]
fn test_streaming_early_return() {
    let files = HashMap::from([
        (
            "main.koi".into(),
            "#emit \"m1\"\n#include \"sub.koi\"\n#emit \"m2\"\n".into(),
        ),
        (
            "sub.koi".into(),
            "#emit \"s1\"\n#return\n#emit \"s_skipped\"\n".into(),
        ),
    ]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("main.koi").unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["m1", "s1", "m2"]);
}

#[test]
fn test_streaming_switch_does_not_grow_call_stack() {
    let mut files = HashMap::new();
    for i in 0..20 {
        let content = if i < 19 {
            format!(
                "#emit \"f{}\"\n#switch_file \"f{}.koi\"\n#emit \"dead\"\n",
                i,
                i + 1
            )
        } else {
            format!("#emit \"f{}\"\n", i)
        };
        files.insert(format!("f{}.koi", i), content);
    }
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    rt.set_max_call_depth(4);
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("f0.koi").unwrap();
    let expected: Vec<String> = (0..20).map(|i| format!("f{}", i)).collect();
    assert_eq!(*log.lock().unwrap(), expected);
}

#[test]
fn test_cached_include_reuses_unit_and_invalidate_reopens() {
    let files = HashMap::from([
        (
            "main.koi".into(),
            "#include \"common.koi\"\n#include \"common.koi\"\n#include \"common.koi\"\n".into(),
        ),
        ("common.koi".into(), "#emit \"hi\"\n".into()),
    ]);
    let (resolver, open_counts) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    rt.enable_cache();
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("main.koi").unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["hi", "hi", "hi"]);
    assert_eq!(open_counts.lock().unwrap().get("common.koi"), Some(&1));

    // Invalidate common.koi and run again; should re-open once more.
    rt.invalidate_source(&SourceId::Named("common.koi".into()));
    rt.execute_file("main.koi").unwrap();
    assert_eq!(open_counts.lock().unwrap().get("common.koi"), Some(&2));
}

#[test]
fn test_cross_file_jump_to_label_with_lazy_probing() {
    let files = HashMap::from([
        (
            "a.koi".into(),
            "#emit \"a_start\"\n#goto_file \"b.koi\" \"target\"\n#emit \"a_skipped\"\n".into(),
        ),
        (
            "b.koi".into(),
            "#emit \"b_skipped\"\n#label \"other\"\n#emit \"b_other\"\n#label \"target\"\n#emit \"b_target\"\n".into(),
        ),
    ]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    rt.set_label_extractor(label_extractor);
    rt.enable_cache();
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("a.koi").unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["a_start", "b_target"]);
}

#[test]
fn test_ping_pong_cross_file_jumps() {
    let files = HashMap::from([
        (
            "a.koi".into(),
            "#emit \"a1\"\n#goto_file \"b.koi\" \"b1\"\n#label \"a2\"\n#emit \"a2\"\n#goto_file \"b.koi\" \"b2\"\n".into(),
        ),
        (
            "b.koi".into(),
            "#label \"b1\"\n#emit \"b1\"\n#goto_file \"a.koi\" \"a2\"\n#label \"b2\"\n#emit \"b2\"\n".into(),
        ),
    ]);
    let (resolver, open_counts) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    rt.set_label_extractor(label_extractor);
    rt.enable_cache();
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("a.koi").unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["a1", "b1", "a2", "b2"]);
    assert_eq!(open_counts.lock().unwrap().get("a.koi"), Some(&1));
    assert_eq!(open_counts.lock().unwrap().get("b.koi"), Some(&1));
}

#[test]
fn test_same_file_subroutine_call_and_recursion() {
    let script = r#"
#emit "start"
#call_local "sub"
#emit "done"
#return
#label "sub"
#dec_and_recurse "sub"
#emit "unwinding"
#return
"#;

    let mut rt = Runtime::new();
    rt.set_label_extractor(label_extractor);
    rt.enable_cache();
    let (env, log, counter, _, _) = ScriptEnv::new();
    *counter.lock().unwrap() = 2;
    rt.env_enter(Box::new(env));

    rt.execute_str(script).unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "start",
            "n=2",
            "n=1",
            "n=0",
            "unwinding",
            "unwinding",
            "unwinding",
            "done",
        ]
    );
}

#[test]
fn test_custom_resolver_and_direct_inline_source() {
    let files = HashMap::from([(
        "main.koi".into(),
        "#emit \"before\"\n#call_inline \"#emit \\\"inline1\\\"\\n#emit \\\"inline2\\\"\"\n#emit \"after\"\n"
            .into(),
    )]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("main.koi").unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        vec!["before", "inline1", "inline2", "after"]
    );
}

#[test]
fn test_cycle_include_hits_max_call_depth_with_stack_trace() {
    let files = HashMap::from([
        ("a.koi".into(), "#include \"b.koi\"\n".into()),
        ("b.koi".into(), "#include \"a.koi\"\n".into()),
    ]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    rt.set_max_call_depth(5);
    let (env, _, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    let err = rt.execute_file("a.koi").unwrap_err();
    assert!(matches!(
        err,
        KoiError::MaxCallDepthExceeded { limit: 5, ref stack } if stack.len() == 5
    ));
    let stack = err.call_stack().unwrap();
    assert_eq!(stack[0].display_name, "a.koi");
    assert_eq!(stack[1].display_name, "b.koi");
    assert!(rt.call_stack().is_empty());
}

#[test]
fn test_error_traces_and_atomic_failures() {
    let files = HashMap::from([
        ("main.koi".into(), "#include \"mid.koi\"\n".into()),
        ("mid.koi".into(), "#include \"missing.koi\"\n".into()),
        (
            "bad_label_main.koi".into(),
            "#goto_file \"target.koi\" \"nope\"\n".into(),
        ),
        ("target.koi".into(), "#emit \"only\"\n".into()),
        (
            "bad_pos_main.koi".into(),
            "#call_pos \"target.koi\" 99\n".into(),
        ),
    ]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    rt.set_label_extractor(label_extractor);
    rt.enable_cache();
    let (env, _, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    // Missing file carries full include stack main.koi -> mid.koi
    let err = rt.execute_file("main.koi").unwrap_err();
    assert!(matches!(err.root_cause(), KoiError::SourceResolve { .. }));
    let stack = err.call_stack().unwrap();
    assert_eq!(stack.len(), 2);
    assert_eq!(stack[0].display_name, "main.koi");
    assert_eq!(stack[1].display_name, "mid.koi");

    // Missing cross-file label fails with LabelNotFound and stack trace
    let err = rt.execute_file("bad_label_main.koi").unwrap_err();
    assert!(matches!(
        err.root_cause(),
        KoiError::LabelNotFound { label, .. } if label == "nope"
    ));
    assert_eq!(err.call_stack().unwrap().len(), 1);

    // Out-of-bounds position fails with PositionOutOfBounds
    let err = rt.execute_file("bad_pos_main.koi").unwrap_err();
    assert!(matches!(
        err.root_cause(),
        KoiError::PositionOutOfBounds {
            position: 99,
            len: 1
        }
    ));
}

#[test]
fn test_streaming_mode_rejects_position_and_label_entries() {
    let files = HashMap::from([
        ("a.koi".into(), "#goto_file \"b.koi\" \"lbl\"\n".into()),
        ("a_pos.koi".into(), "#call_pos \"b.koi\" 0\n".into()),
        ("b.koi".into(), "#label \"lbl\"\n".into()),
    ]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    let (env, _, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    let err = rt.execute_file("a.koi").unwrap_err();
    assert!(matches!(err.root_cause(), KoiError::CacheRequired { .. }));

    let err = rt.execute_file("a_pos.koi").unwrap_err();
    assert!(matches!(err.root_cause(), KoiError::CacheRequired { .. }));
}

#[test]
fn test_lifecycle_hooks_and_env_stack_orthogonality() {
    let files = HashMap::from([
        (
            "main.koi".into(),
            "#include \"setup.koi\"\n#extra\n#switch_file \"tail.koi\"\n".into(),
        ),
        ("setup.koi".into(), "#push_extra_env\n".into()),
        ("tail.koi".into(), "#extra\n".into()),
    ]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    let (env, log, _, starts, ends) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("main.koi").unwrap();
    assert_eq!(*starts.lock().unwrap(), 1);
    assert_eq!(*ends.lock().unwrap(), 1);
    assert_eq!(*log.lock().unwrap(), vec!["extra_env", "extra_env"]);
}

#[test]
fn test_dynamic_cache_switching_across_files() {
    let files = HashMap::from([
        (
            "main.koi".into(),
            "#emit \"m1\"\n#enable_cache\n#include \"sub.koi\"\n#emit \"m2\"\n".into(),
        ),
        (
            "sub.koi".into(),
            "#emit \"s1\"\n#disable_cache\n#emit \"s2\"\n".into(),
        ),
    ]);
    let (resolver, _) = CountingMemoryResolver::new(files);

    let mut rt = Runtime::new();
    rt.set_resolver(Box::new(resolver));
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_file("main.koi").unwrap();
    assert!(!rt.is_cache_enabled());
    assert_eq!(*log.lock().unwrap(), vec!["m1", "s1", "s2", "m2"]);
}

#[test]
fn test_probe_until_does_not_jump() {
    let script = "#emit \"before\"\n#probe_marker\n#emit \"between\"\n#marker\n#emit \"after\"\n";
    let mut rt = Runtime::new();
    rt.enable_cache();
    let (env, log, _, _, _) = ScriptEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_str(script).unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        vec!["before", "between", "marker", "after"]
    );
}
