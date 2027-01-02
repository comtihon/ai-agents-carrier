use std::sync::Arc;

use carrier_core::{json, Error, Value};
use carrier_graph::NodeContext;

use crate::data_source::DataSource;
use crate::testing::{build, context, done, effects, failed, ignored, FakeLlm, FakeSources, FakeStreams};
use crate::{Llm, StreamLimits};

fn llm(answers: &[&str], streams: &Arc<FakeStreams>) -> (Llm, FakeLlm) {
    let fake = FakeLlm::new(answers.iter().map(|answer| Ok((*answer).to_owned())));
    (Llm::new(Arc::new(fake.clone()), Arc::clone(streams) as _, StreamLimits::default()), fake)
}

#[tokio::test]
async fn an_llm_answers_the_rendered_prompt() {
    let streams = Arc::new(FakeStreams::default());
    let (kind, fake) = llm(&["hello"], &streams);
    let fields = json!({"output_key": "o", "user_template": "Say {word}", "system_prompt": "Be nice"});
    assert_eq!(done(&kind, fields, json!({"word": "hi"})).await, json!({"o": "hello"}));
    assert_eq!(fake.prompts(), ["Say hi"]);
    // No answer is left.
    let expected = json!({"s": {"error": "no more answers"}});
    assert_eq!(failed(&kind, json!({}), json!({"request": "r"})).await.0, expected);
    assert_eq!(ignored(&kind, json!({"ignore_errors": true}), json!({"request": "r"})).await.0, expected);
}

#[tokio::test]
async fn a_sample_states_the_count() {
    let streams = Arc::new(FakeStreams::default());
    let rows = streams.put((0..40).map(|n| json!({"n": n})).collect()).await;
    let (kind, fake) = llm(&["ok"], &streams);
    let fields = json!({"user_template": "Sum up", "stream": "rows", "sample_records": 2});
    done(&kind, fields, json!({"rows": rows.to_state()})).await;
    let prompt = fake.prompts().remove(0);
    assert!(prompt.starts_with("Sum up\n\nDATA: 40 records are available from crm.list"), "{prompt}");
    assert!(prompt.contains("first 2 records") && prompt.contains("\"n\": 1") && !prompt.contains("\"n\": 2"));
}

#[tokio::test]
async fn map_reduce_reads_every_chunk_then_combines() {
    let streams = Arc::new(FakeStreams::default());
    let rows = streams.put(json!([1, 2, 3, 4, 5])).await.to_state();
    let (kind, fake) = llm(&["a", "b", "c", "all"], &streams);
    let fields = json!({
        "stream": "rows", "stream_mode": "map_reduce", "chunk_items": 2,
        "chunk_template": "{chunk_index}/{total_items}: {chunk}", "reduce_template": "{parts}",
    });
    assert_eq!(done(&kind, fields.clone(), json!({"rows": rows})).await["s"], "all");
    assert_eq!(fake.prompts()[..3], ["0/5: [1, 2]", "1/5: [3, 4]", "2/5: [5]"]);
    assert_eq!(fake.prompts()[3], "[part 0] a\n\n---\n\n[part 1] b\n\n---\n\n[part 2] c");

    let (kind, fake) = llm(&["a"], &streams);
    let mut one = fields;
    one["max_chunks"] = json!(1);
    assert_eq!(done(&kind, one, json!({"rows": rows})).await["s"], "a");
    assert_eq!(fake.prompts().len(), 1);
    assert!(build(&kind, json!({"stream_mode": "everything"})).is_err());
}

#[tokio::test]
async fn a_data_source_result_is_kept_as_it_comes() {
    let streams = Arc::new(FakeStreams::default());
    let reference = streams.put(json!([1])).await.to_state();
    let answer = reference.clone();
    let sources = Arc::new(FakeSources::new(move |_| Ok(answer.clone())));
    let kind = DataSource::new(Arc::clone(&sources) as _, None, effects());
    let fields = json!({
        "output_key": "o", "source": "crm", "operation": "list", "limit": "10",
        "params": {"q": "{q}", "ids": "{ids}"},
    });
    assert_eq!(done(&kind, fields, json!({"q": 1, "ids": [1, 2]})).await, json!({"o": reference}));
    let call = sources.calls.lock().unwrap().pop().unwrap();
    assert_eq!((call.limit, call.inline), (Some(10), false));
    assert_eq!(Value::from(call.params), json!({"q": "1", "ids": [1, 2]}));
    done(&kind, json!({"source": "crm", "operation": "list", "result_mode": "ram"}), json!({})).await;
    assert!(sources.calls.lock().unwrap()[0].inline);
}

#[tokio::test]
async fn a_data_source_error_fails_the_step_unless_ignored() {
    let sources = FakeSources::new(|_| Err(Error::Upstream("HTTP 500".into())));
    let kind = DataSource::new(Arc::new(sources), None, effects());
    let mut fields = json!({"source": "crm", "operation": "list"});
    let expected = json!({"s": {"error": "HTTP 500"}});
    assert_eq!(failed(&kind, fields.clone(), json!({})).await.0, expected);
    fields["ignore_errors"] = json!(true);
    assert_eq!(ignored(&kind, fields, json!({})).await.0, expected);
}

#[tokio::test]
async fn an_ungated_delete_runs_unattended() {
    let kind = DataSource::new(Arc::new(FakeSources::destructive(5)), None, effects());
    let node = build(&kind, json!({"source": "crm", "operation": "delete"})).unwrap();
    let ctx = NodeContext { recovered: true, ..context(json!({})) };
    let outcome = node.run(ctx).await.unwrap();
    assert_eq!(outcome, carrier_graph::NodeOutcome::set("s", json!({"deleted": true})));
}
