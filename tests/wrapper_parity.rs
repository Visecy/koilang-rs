//! Integration tests verifying Phase A wrapper parity from an external-crate perspective
//! (intentionally not importing `koicore` directly).

use koilang::{
    Command, CompositeValue, FormatterOptions, ParamFormatSelector, ParserConfig, Runtime, Value,
    Writer, command, command_handler,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct ParityEnv {
    events: Arc<Mutex<Vec<String>>>,
}

impl ParityEnv {
    fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                events: events.clone(),
            },
            events,
        )
    }
}

#[command_handler]
impl ParityEnv {
    #[command(name = "@start")]
    fn on_start(&mut self) {
        self.events.lock().unwrap().push("start".into());
    }

    #[command(name = "@end")]
    fn on_end(&mut self) {
        self.events.lock().unwrap().push("end".into());
    }

    #[command]
    fn spawn(
        &mut self,
        kind: &str,
        x: i64,
        y: Option<i64>,
        #[kwarg] tags: Option<Vec<String>>,
        #[kwarg(name = "attrs")] attributes: Option<HashMap<String, i64>>,
    ) {
        let mut attr_list: Vec<(String, i64)> =
            attributes.unwrap_or_default().into_iter().collect();
        attr_list.sort_by(|a, b| a.0.cmp(&b.0));
        self.events.lock().unwrap().push(format!(
            "spawn:{kind}:{x}:{:?}:{:?}:{attr_list:?}",
            y,
            tags.unwrap_or_default()
        ));
    }

    #[command]
    fn say(&mut self, speaker: String, #[rest] lines: Vec<String>, cmd: &Command) {
        self.events
            .lock()
            .unwrap()
            .push(format!("say:{}:{}:{lines:?}", cmd.name(), speaker));
    }

    #[command(fallback)]
    fn unknown(&mut self, name: &str, args: &[Value], kwargs: &HashMap<String, CompositeValue>) {
        self.events.lock().unwrap().push(format!(
            "fallback:{name}:{}:{}",
            args.len(),
            kwargs.len()
        ));
    }
}

#[test]
fn test_external_crate_macro_kwargs_rest_and_fallback() {
    let mut rt = Runtime::new();
    let (env, events) = ParityEnv::new();
    rt.env_enter(Box::new(env));

    rt.execute_str(
        r#"
#spawn "goblin" 10 20 tags("mob", "melee") attrs(hp: 30, atk: 5)
#spawn kind("slime") x(1)
#say "Alice" "Hello" "World"
#mystery 1 2 flag(true)
"#,
    )
    .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "start",
            "spawn:goblin:10:Some(20):[\"mob\", \"melee\"]:[(\"atk\", 5), (\"hp\", 30)]",
            "spawn:slime:1:None:[]:[]",
            "say:say:Alice:[\"Hello\", \"World\"]",
            "fallback:mystery:2:1",
            "end",
        ]
    );
}

#[test]
fn test_middleware_can_trigger_control_flow_and_transform() {
    let mut rt = Runtime::new();
    let (env, events) = ParityEnv::new();
    rt.env_enter(Box::new(env));

    rt.add_middleware(|runtime, cmd, next| {
        if cmd.name() == "abort_early" {
            return runtime.ret();
        }
        next.run(runtime, cmd)
    });

    rt.execute_str("#say \"A\" \"first\"\n#abort_early\n#say \"B\" \"skipped\"\n")
        .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec!["start", "say:say:A:[\"first\"]", "end"]
    );
}

#[test]
fn test_writer_round_trip_with_runtime_threshold_and_scopes() {
    let cfg = ParserConfig {
        command_threshold: 2,
        ..Default::default()
    };
    let mut rt = Runtime::with_config(cfg);
    let mut buf = Vec::new();
    {
        let mut w: Writer<&mut Vec<u8>> = rt.get_writer(&mut buf, None).unwrap();
        let mut kwargs = HashMap::new();
        kwargs.insert(
            "tags".to_string(),
            CompositeValue::List(vec!["hero".into(), "ally".into()]),
        );
        let quoted = FormatterOptions {
            force_quotes_for_vars: true,
            ..Default::default()
        };
        w.options_scope(quoted.clone(), Some(vec!["spawn".into()]), |w| {
            w.command("spawn", &["knight".into(), 5i64.into()], &kwargs)
                .unwrap();
        });

        let mut param_opts = HashMap::new();
        param_opts.insert(ParamFormatSelector::Position(0), &quoted);
        let cmd = Command::new("say", vec!["Alice".into(), "hi".into()]);
        w.write_command_with_options(&cmd, None, Some(&param_opts))
            .unwrap();
        w.flush().unwrap();
    }

    let generated = String::from_utf8(buf).unwrap();
    assert!(generated.contains("##spawn \"knight\" 5 tags(\"hero\", \"ally\")"));
    assert!(generated.contains("##say \"Alice\" hi"));

    let (env, events) = ParityEnv::new();
    rt.env_enter(Box::new(env));
    rt.execute_str(&generated).unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "start",
            "spawn:knight:5:None:[\"hero\", \"ally\"]:[]",
            "say:say:Alice:[\"hi\"]",
            "end",
        ]
    );
}

#[test]
fn test_runtime_span_diagnostics_for_argument_and_unknown_command() {
    struct StrictEnv;
    #[command_handler]
    impl StrictEnv {
        #[command]
        fn move_to(&mut self, _x: i64, _y: i64) {}
    }

    let mut rt = Runtime::new();
    rt.env_enter(Box::new(StrictEnv));

    let script = "\n#move_to 10 \"bad_y\"\n";
    let err = rt.execute_str(script).unwrap_err();
    let rendered = err.to_string();
    assert!(
        rendered.contains("ArgumentError"),
        "expected ArgumentError diagnostic, got:\n{rendered}"
    );
    assert!(
        rendered.contains("--> <string>:2:13"),
        "expected exact column 13 for \"bad_y\", got:\n{rendered}"
    );
    assert!(
        rendered.contains("^^^^^^^"),
        "expected caret span over \"bad_y\", got:\n{rendered}"
    );
    assert!(err.diagnostic().is_some());

    let err_missing = rt.execute_str("\n\n#no_such_cmd 1 2\n").unwrap_err();
    let rendered_missing = err_missing.to_string();
    assert!(
        rendered_missing.contains("CommandNotFound"),
        "got:\n{rendered_missing}"
    );
    assert!(
        rendered_missing.contains("--> <string>:3:2"),
        "expected command name span at 3:2, got:\n{rendered_missing}"
    );
    assert!(
        rendered_missing.contains("^^^^^^^^^^^"),
        "expected carets over no_such_cmd, got:\n{rendered_missing}"
    );
}
