use super::*;
use cosmo_ipc::{ConfirmOutcome, TurnResult};
use serde_json::{Value, json};

#[derive(Default)]
struct Clicks(Mutex<Vec<Value>>);
impl ToolHost for Clicks {
    fn tool_schemas(&self) -> Vec<Value> {
        vec![]
    }
    fn annotations_of(&self, _: &str) -> cosmo_gate::Annotations {
        Default::default()
    }
    fn execute(&self, tool: &str, args: Value) -> futures::future::BoxFuture<'_, String> {
        assert_eq!(tool, "click");
        self.0.lock().unwrap().push(args);
        Box::pin(async { "done".into() })
    }
}

async fn approve(source: Option<UtteranceSource>) {
    let engine = Engine::new(Default::default(), broadcast::channel(16).0).await;
    let clicks = Arc::new(Clicks::default());
    engine.attach_tools(clicks.clone(), 1);
    let gate = engine.gate();
    gate.begin_turn();
    let first = gate.park("click", json!({"x":1}), "first".into());
    let second = gate.park("click", json!({"x":2}), "second".into());
    let (summary, expected, waiting) = if let Some(source) = source {
        let TurnResult::ConfirmedLocally { token, summary, .. } =
            engine.utterance("confirm".into(), source).await
        else {
            panic!("expected local confirmation")
        };
        assert_eq!(token, first);
        (summary, 1, second)
    } else {
        let Response::Confirm {
            outcome: ConfirmOutcome::Executed { token, summary, .. },
        } = engine
            .handle(Command::Confirm {
                token: second.clone(),
            })
            .await
        else {
            panic!("expected token confirmation")
        };
        assert_eq!(token, second);
        (summary, 2, first)
    };
    assert_eq!(summary, "done");
    let tools = engine.tools.lock().unwrap().clone().unwrap();
    let blocked = tools.execute("click", json!({"x":3})).await;
    assert_eq!(blocked, "Input blocked during approval.");
    assert_eq!(*clicks.0.lock().unwrap(), vec![json!({"x":expected})]);
    let pending = gate.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].token, waiting);
}

#[tokio::test]
async fn token_runs_only_the_named_click() {
    approve(None).await;
}
#[tokio::test]
async fn spoken_confirm_runs_only_the_oldest_click() {
    approve(Some(UtteranceSource::KeyHeld)).await;
}
#[tokio::test]
async fn typed_confirm_runs_only_the_oldest_click() {
    approve(Some(UtteranceSource::Typed)).await;
}
