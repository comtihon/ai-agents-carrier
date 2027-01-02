use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::interrupt::{Decision, Resume};
use carrier_core::model::{Caller, RunStatus, Subject, WorkflowDefinition};
use carrier_core::ports::{KeyValueStore, MaintenanceJob, OperationInfo, Repository, RunResumer};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_datasources::service::{ApprovalRequest, Approvals, Verdict};
use carrier_datasources::DestructivePlan;
use carrier_graph::{NodeContext, NodeOutcome};
use carrier_store::MemoryStore;
use chrono::{TimeDelta, Utc};

use super::*;
use crate::data_source::DataSource;
use crate::effects::{EffectKey, Effects};
use crate::meta_llm::MetaLlm;
use crate::testing::{build, context, object, workflow, FakeChat, FakeLlm, FakeSources};

struct Fixture {
    service: Arc<ApprovalService>,
    cases: Arc<dyn Repository<ApprovalCase>>,
    chat: Arc<FakeChat>,
    llm: FakeLlm,
    store: MemoryStore,
}

async fn fixture(answers: impl IntoIterator<Item = &'static str>) -> Fixture {
    let (store, chat) = (MemoryStore::new(), Arc::new(FakeChat::default()));
    let llm = FakeLlm::new(answers.into_iter().map(|answer| Ok(answer.to_owned())));
    let workflows = store.repository::<WorkflowDefinition>();
    workflows.insert(&workflow(json!({}))).await.unwrap();
    let cases: Arc<dyn Repository<ApprovalCase>> = Arc::new(store.repository::<ApprovalCase>());
    let config = ApprovalConfig {
        auto_decide_threshold: 3,
        channel: Some("C1".into()),
        poll: Duration::from_millis(1),
        ..ApprovalConfig::default()
    };
    let meta = MetaLlm::new(Arc::new(llm.clone()), None, Some("meta".into()));
    let service =
        ApprovalService::new(Arc::clone(&cases), Arc::new(workflows), Some(meta), Some(Arc::clone(&chat) as _), config);
    Fixture { service: Arc::new(service), cases, chat, llm, store }
}

impl Fixture {
    /// Decisions in this bucket, oldest first.
    async fn decided(&self, decisions: &[(CaseStatus, DecisionSource)]) {
        for (index, (status, source)) in decisions.iter().enumerate() {
            let case = ApprovalCase {
                id: format!("old{index}"),
                status: *status,
                decision_source: Some(*source),
                history_key: history_key("wf", "crm", "delete"),
                datasource_id: "crm".into(),
                operation: "delete".into(),
                decided_at: Some(Utc::now() - TimeDelta::hours(100 - index as i64)),
                affected_rows: 1,
                ..ApprovalCase::default()
            };
            self.cases.insert(&case).await.unwrap();
        }
    }

    fn step(&self, sources: &Arc<FakeSources>) -> DataSource {
        let effects = Effects::new(Arc::new(self.store.key_values()));
        DataSource::new(Arc::clone(sources) as _, Some(Arc::clone(&self.service)), effects)
    }

    fn desk(&self) -> (ApprovalDesk, Arc<Runs>) {
        let runs = Arc::new(Runs { status: Mutex::new(Some(RunStatus::WaitingApproval)), resumed: Mutex::default() });
        (ApprovalDesk::new(Arc::clone(&self.service), Arc::clone(&runs) as _), runs)
    }

    async fn only_case(&self) -> ApprovalCase {
        let mut cases = self.cases.find(object(json!({"run_id": "run-1"}))).await.unwrap();
        assert_eq!(cases.len(), 1);
        cases.remove(0)
    }
}

struct Runs {
    status: Mutex<Option<RunStatus>>,
    resumed: Mutex<Vec<Decision>>,
}

#[async_trait]
impl RunResumer for Runs {
    async fn resume(&self, _: &str, _: Option<&str>, value: Resume) -> Result<()> {
        if *self.status.lock().unwrap() != Some(RunStatus::WaitingApproval) {
            return Err(Error::Conflict("Run is not awaiting approval".into()));
        }
        let Resume::Decision(decision) = value else { panic!("not a decision") };
        self.resumed.lock().unwrap().push(decision);
        Ok(())
    }

    async fn status(&self, _: &str) -> Result<Option<RunStatus>> {
        Ok(*self.status.lock().unwrap())
    }
}

fn delete() -> Value {
    json!({"output_key": "out", "source": "crm", "operation": "delete", "params": {"id": "7"}})
}

async fn run(kind: &DataSource, ctx: NodeContext) -> NodeOutcome {
    build(kind, delete()).unwrap().run(ctx).await.unwrap()
}

fn resumed(suspended: &NodeOutcome, decision: Decision) -> NodeContext {
    let NodeOutcome::Suspend { scratch, .. } = suspended else { panic!("not suspended: {suspended:?}") };
    NodeContext {
        resume: Some(Resume::Decision(decision).into_value()),
        scratch: scratch.clone(),
        ..context(json!({}))
    }
}

fn by(name: &str, approved: bool) -> Decision {
    Decision {
        approved,
        approver_name: Some(name.into()),
        approver_source: Some("slack".into()),
        ..Decision::default()
    }
}

#[tokio::test]
async fn a_delete_waits_for_a_person_and_runs_once_approved() {
    let (f, sources) = (fixture([]).await, Arc::new(FakeSources::destructive(12)));
    let kind = f.step(&sources);
    let suspended = run(&kind, context(json!({}))).await;
    assert!(sources.params().is_empty());
    let case = f.only_case().await;
    let NodeOutcome::Suspend { interrupt, .. } = &suspended else { panic!() };
    let payload = &interrupt.payload["payload"];
    assert_eq!(payload["type"], "datasource_approval");
    assert_eq!((&payload["affected_rows"], &payload["case_id"]), (&json!(12), &json!(case.id)));
    assert_eq!(interrupt.payload["rejection_continues"], false);

    let NodeOutcome::Done(update) = run(&kind, resumed(&suspended, by("Ann", true))).await else { panic!() };
    assert_eq!(Value::from(update), json!({"out": {"deleted": true}, "_approval_case_id": case.id}));
    let case = f.only_case().await;
    assert_eq!((case.status, case.decision_source), (CaseStatus::Approved, Some(DecisionSource::Slack)));
    assert_eq!(case.decided_by_name, "Ann");
    assert_eq!(sources.params(), [json!({"id": "7"})]);
}

#[tokio::test]
async fn a_rejected_delete_is_skipped() {
    let (f, sources) = (fixture([]).await, Arc::new(FakeSources::destructive(2)));
    let kind = f.step(&sources);
    let suspended = run(&kind, context(json!({}))).await;
    let decision = Decision { reason: Some("too many".into()), ..by("Ann", false) };
    let NodeOutcome::Done(update) = run(&kind, resumed(&suspended, decision)).await else { panic!() };
    assert_eq!(update["out"]["skipped"], true);
    assert_eq!((&update["out"]["reason"], &update["out"]["affected_rows"]), (&json!("too many"), &json!(2)));
    assert!(sources.params().is_empty());
}

#[tokio::test]
async fn a_step_that_runs_again_keeps_its_case_and_message() {
    let (f, sources) = (fixture([]).await, Arc::new(FakeSources::destructive(2)));
    let kind = f.step(&sources);
    run(&kind, context(json!({}))).await;
    run(&kind, NodeContext { recovered: true, ..context(json!({})) }).await;
    f.only_case().await;
    assert_eq!(f.chat.posts().len(), 1);
}

#[tokio::test]
async fn an_interrupted_delete_is_not_repeated() {
    let (f, sources) = (fixture([]).await, Arc::new(FakeSources::destructive(2)));
    let kind = f.step(&sources);
    let suspended = run(&kind, context(json!({}))).await;
    let ctx = resumed(&suspended, by("Ann", true));
    let key = EffectKey::of(&ctx, &format!("call:{}", f.only_case().await.id));
    let effects = Effects::new(Arc::new(f.store.key_values()) as Arc<dyn KeyValueStore>);
    effects.record(&key, json!({"done": false})).await.unwrap();
    let NodeOutcome::Failed { update, .. } = run(&kind, ctx).await else { panic!() };
    assert!(update["out"]["error"].as_str().unwrap().contains("may already have taken effect"));
    assert!(sources.params().is_empty());
}

#[tokio::test]
async fn nothing_to_delete_and_reads_need_no_approval() {
    let f = fixture([]).await;
    for sources in [FakeSources::destructive(0), FakeSources::new(|_| Ok(json!({"deleted": true})))] {
        let sources = Arc::new(sources);
        let NodeOutcome::Done(update) = run(&f.step(&sources), context(json!({}))).await else { panic!() };
        assert_eq!(Value::from(update), json!({"out": {"deleted": true}}));
    }
    assert!(f.chat.posts().is_empty());
}

const APPROVED: (CaseStatus, DecisionSource) = (CaseStatus::Approved, DecisionSource::Ui);

#[tokio::test]
async fn a_streak_lets_the_meta_llm_decide_and_people_veto() {
    let f = fixture(["DECISION: APPROVE\nREASON: as before"]).await;
    f.decided(&[APPROVED; 3]).await;
    let sources = Arc::new(FakeSources::destructive(2));
    let kind = f.step(&sources);
    let suspended = run(&kind, context(json!({}))).await;
    let NodeOutcome::Suspend { interrupt, .. } = &suspended else { panic!("{suspended:?}") };
    assert_eq!(interrupt.payload["rejection_continues"], true);
    let case = f.only_case().await;
    assert!(case.held && case.meta_llm.as_ref().unwrap().autonomous);
    assert_eq!((case.status, case.decision_source), (CaseStatus::Approved, Some(DecisionSource::MetaLlm)));
    assert!(f.chat.posts()[0]["body"]["text"].as_str().unwrap().starts_with("Auto-approved"));

    let (desk, runs) = f.desk();
    // Nothing happens while the window is open.
    assert_eq!(desk.run(Object::new()).await.unwrap()["resumed"], 0);
    let vetoed = desk.veto(&case.id, "Bob").await.unwrap().unwrap();
    assert_eq!((vetoed.status, vetoed.vetoed_by.as_str()), (CaseStatus::Cancelled, "Bob"));
    let decision = runs.resumed.lock().unwrap().pop().unwrap();
    assert!(!decision.approved);
    let NodeOutcome::Done(update) = run(&kind, resumed(&suspended, decision)).await else { panic!() };
    assert_eq!(update["out"]["reason"], "Cancelled by Bob during the veto window");
    assert!(sources.params().is_empty());
    assert!(!f.only_case().await.held);
    assert!(desk.veto(&case.id, "Bob").await.unwrap().is_none());
}

#[tokio::test]
async fn a_held_run_goes_on_after_the_veto_window() {
    let f = fixture(["DECISION: APPROVE\nREASON: as before"]).await;
    f.decided(&[APPROVED; 3]).await;
    let sources = Arc::new(FakeSources::destructive(2));
    let kind = f.step(&sources);
    let suspended = run(&kind, context(json!({}))).await;
    let mut case = f.only_case().await;
    case.veto_deadline = Some(Utc::now() - TimeDelta::seconds(1));
    f.cases.put(&case).await.unwrap();
    let (desk, runs) = f.desk();
    assert_eq!(desk.run(Object::new()).await.unwrap()["resumed"], 1);
    let decision = runs.resumed.lock().unwrap().pop().unwrap();
    let NodeOutcome::Done(update) = run(&kind, resumed(&suspended, decision)).await else { panic!() };
    assert_eq!(update["out"], json!({"deleted": true}));
    assert_eq!(f.only_case().await.decision_source, Some(DecisionSource::MetaLlm));
    assert_eq!(desk.run(Object::new()).await.unwrap()["resumed"], 0);
}

#[tokio::test]
async fn the_meta_llm_only_advises_without_a_streak_it_agrees_with() {
    const REJECTED: (CaseStatus, DecisionSource) = (CaseStatus::Rejected, DecisionSource::Slack);
    const BY_MODEL: (CaseStatus, DecisionSource) = (CaseStatus::Approved, DecisionSource::MetaLlm);
    let cases: [(&[_], &str, bool); 5] = [
        (&[APPROVED, APPROVED], "APPROVE", false),
        (&[APPROVED, REJECTED, APPROVED, APPROVED], "APPROVE", false),
        (&[APPROVED, APPROVED, APPROVED, BY_MODEL], "APPROVE", false),
        (&[APPROVED, APPROVED, APPROVED], "REJECT", false),
        (&[REJECTED, REJECTED, REJECTED], "REJECT", true),
    ];
    for (history, answer, decides) in cases {
        let answer: &'static str = if answer == "APPROVE" { "DECISION: APPROVE" } else { "decision: reject" };
        let f = fixture([answer]).await;
        f.decided(history).await;
        let outcome = run(&f.step(&Arc::new(FakeSources::destructive(2))), context(json!({}))).await;
        let case = f.only_case().await;
        assert_eq!(case.meta_llm.unwrap().autonomous, decides, "{history:?}");
        assert_eq!(case.status == CaseStatus::Pending, !decides, "{history:?}");
        assert_eq!(matches!(outcome, NodeOutcome::Suspend { .. }), !decides, "{history:?}");
    }
}

#[tokio::test]
async fn no_history_or_a_silent_model_means_no_advice() {
    let f = fixture([]).await;
    run(&f.step(&Arc::new(FakeSources::destructive(2))), context(json!({}))).await;
    assert!(f.llm.prompts().is_empty());
    assert_eq!(f.only_case().await.meta_llm, None);

    let f = fixture([]).await;
    f.decided(&[APPROVED]).await;
    run(&f.step(&Arc::new(FakeSources::destructive(2))), context(json!({}))).await;
    assert_eq!(f.llm.prompts().len(), 1);
    assert_eq!(f.only_case().await.status, CaseStatus::Pending);
}

#[tokio::test]
async fn generated_writes_are_on_probation() {
    let f = fixture(["DECISION: APPROVE\nREASON: fine"]).await;
    f.decided(&[APPROVED; 3]).await;
    let info = OperationInfo { generated_write: true, ..OperationInfo::default() };
    let case = f.service.open(NewCase { info, ..new_case(Surface::Mcp) }).await.unwrap();
    assert_eq!(case.status, CaseStatus::Pending);
    let reason = case.meta_llm.unwrap().reason;
    assert!(reason.contains("[held for review: generated-code write, 3 of 5 human approvals so far]"), "{reason}");
}

fn new_case(surface: Surface) -> NewCase {
    NewCase {
        surface,
        workflow_id: "wf".into(),
        run_id: "run-1".into(),
        source: "crm".into(),
        operation: "delete".into(),
        ..NewCase::default()
    }
}

#[tokio::test]
async fn the_desk_moves_the_run_with_the_case() {
    let (f, sources) = (fixture([]).await, Arc::new(FakeSources::destructive(2)));
    run(&f.step(&sources), context(json!({}))).await;
    let id = f.only_case().await.id;
    let (desk, runs) = f.desk();
    let ann = || Reviewer { name: "Ann".into(), id: "u1".into(), source: DecisionSource::Mcp };
    assert_eq!(desk.answer(&id, true, ann(), "").await.unwrap().status, CaseStatus::Approved);
    let decision = runs.resumed.lock().unwrap().pop().unwrap();
    assert_eq!((decision.approver_source.as_deref(), decision.approved), (Some("mcp"), true));

    *runs.status.lock().unwrap() = Some(RunStatus::Failed);
    let error = desk.answer(&id, true, ann(), "").await.unwrap_err();
    assert!(matches!(&error, Error::Conflict(why) if why.contains("has been cancelled")), "{error}");
    assert_eq!(f.only_case().await.status, CaseStatus::Cancelled);
    assert_eq!(
        desk.answer(&id, true, ann(), "").await.unwrap_err(),
        Error::Conflict("Approval case is already cancelled".into())
    );
}

#[tokio::test]
async fn a_tool_call_is_decided_directly_and_expires() {
    let f = fixture([]).await;
    let (desk, _) = f.desk();
    let case = f.service.open(new_case(Surface::Mcp)).await.unwrap();
    let by = Reviewer { name: "Ann".into(), ..Reviewer::default() };
    desk.answer(&case.id, false, by.clone(), "no").await.unwrap();
    let case = f.service.wait(&case.id).await.unwrap();
    assert_eq!((case.status, case.reason.as_str()), (CaseStatus::Rejected, "no"));
    // The outcome goes into the case's thread.
    let last = f.chat.posts().pop().unwrap();
    assert_eq!((&last["thread"], &last["body"]["text"]), (&json!("1.0"), &json!("🚫 Rejected by Ann — no")));

    let mut late = f.service.open(new_case(Surface::Mcp)).await.unwrap();
    late.created_at = Utc::now() - TimeDelta::hours(2);
    f.cases.put(&late).await.unwrap();
    assert_eq!(desk.run(Object::new()).await.unwrap()["expired"], 1);
    let late = f.service.get(&late.id).await.unwrap().unwrap();
    assert_eq!((late.status, late.reason.as_str()), (CaseStatus::Expired, "No decision within 3600s"));
    assert!(f.service.decide(&late.id, true, &by, "").await.unwrap().is_none());
}

#[tokio::test]
async fn cases_of_ended_runs_leave_the_queue_and_come_back_with_a_retry() {
    let (f, sources) = (fixture([]).await, Arc::new(FakeSources::destructive(2)));
    let kind = f.step(&sources);
    run(&kind, context(json!({}))).await;
    let (desk, runs) = f.desk();
    *runs.status.lock().unwrap() = None;
    assert_eq!(desk.run(Object::new()).await.unwrap()["abandoned"], 1);
    assert_eq!(f.only_case().await.status, CaseStatus::Cancelled);
    // The run went on after all.
    run(&kind, NodeContext { recovered: true, ..context(json!({})) }).await;
    assert_eq!(f.only_case().await.status, CaseStatus::Pending);
}

#[tokio::test]
async fn an_approval_covers_one_execution_of_one_change() {
    let f = fixture([]).await;
    let kind = f.step(&Arc::new(FakeSources::destructive(2)));
    let suspended = run(&kind, context(json!({}))).await;
    run(&kind, resumed(&suspended, by("Ann", true))).await;
    // The run is retried and reaches the step again as visit 1.
    let again = run(&kind, context(json!({}))).await;
    assert!(matches!(again, NodeOutcome::Suspend { .. }), "{again:?}");

    // After a crash the step finds more rows than the reviewer was shown.
    let grown = f.step(&Arc::new(FakeSources::destructive(500)));
    run(&grown, NodeContext { recovered: true, ..context(json!({})) }).await;
    let pending = f.cases.find(object(json!({"status": "pending"}))).await.unwrap();
    let mut rows: Vec<_> = pending.iter().map(|case| case.affected_rows).collect();
    rows.sort_unstable();
    assert_eq!(rows, [2, 500]);
}

#[tokio::test]
async fn a_veto_before_the_run_is_held_is_not_lost() {
    let f = fixture(["DECISION: APPROVE"]).await;
    f.decided(&[APPROVED; 3]).await;
    let case = f.service.open(new_case(Surface::Workflow)).await.unwrap();
    f.service.veto(&case.id, "Bob").await.unwrap().unwrap();
    let held = f.service.hold(case).await.unwrap();
    assert_eq!((held.status, held.held), (CaseStatus::Cancelled, false));
}

#[tokio::test]
async fn messages_carry_no_data_values() {
    let f = fixture([]).await;
    let plan = ChangePlan {
        affected_rows: 3,
        targets: vec!["DELETE https://crm/contacts/SECRETID".into()],
        sample: vec![json!("Jane Doe")],
        rows_label: "row 7".into(),
        change_kind: ChangeKind::Write,
        details: object(json!({"Values from": "generated code", "Sheet": "Payroll"})),
    };
    let params = object(json!({"email": "jane@example.com"}));
    f.service.open(NewCase { plan, params, ..new_case(Surface::Mcp) }).await.unwrap();
    let posted = f.chat.posts()[0].to_string();
    for value in ["SECRETID", "Jane", "jane@", "Payroll"] {
        assert!(!posted.contains(value), "{value} in {posted}");
    }
    for fact in ["Spreadsheet write awaiting approval", "3 cells", "row 7", "generated code", "ds_approval_approve"] {
        assert!(posted.contains(fact), "{fact} not in {posted}");
    }
}

#[tokio::test]
async fn try_runs_are_recorded_but_earn_no_trust() {
    let f = fixture([]).await;
    let by = Reviewer { name: "Ann".into(), ..Reviewer::default() };
    let case = f.service.record_confirmed(new_case(Surface::TryRun), by).await.unwrap();
    assert_eq!((case.status, case.surface), (CaseStatus::Approved, Surface::TryRun));
    assert_eq!(f.service.history("wf", "crm", "delete", 25).await.unwrap().streak, 0);
    let filter = CaseFilter { status: Some(CaseStatus::Approved), ..CaseFilter::default() };
    assert_eq!(f.service.list(&filter, 10, 0).await.unwrap().1, 1);
    let hidden = CaseFilter { hidden_datasources: vec!["crm".into()], ..filter };
    assert_eq!(f.service.list(&hidden, 10, 0).await.unwrap().1, 0);
}

#[test]
fn stored_cases_of_every_age_are_read() {
    let case: ApprovalCase = serde_json::from_value(json!({
        "id": "apr_1", "status": "deciding", "surface": "workflow", "change_kind": "other", "affected_rows": 1,
        "datasource_id": "crm", "operation": "delete", "method": "DELETE", "decision_source": null,
        "meta_llm": {"decision": "abstain", "reason": "", "model": "m"},
        "created_at": "2026-01-01T00:00:00Z",
    }))
    .unwrap();
    assert_eq!(case.status, CaseStatus::Pending);
    let summary = case.to_response(true);
    assert_eq!(summary["summary"], "crm.delete [DELETE] — 1 row");
    assert!(summary.get("params").is_none() && summary.get("held").is_none());
    for (name, expected) in
        [(None, DecisionSource::Ui), (Some("mcp"), DecisionSource::Mcp), (Some("bridge"), DecisionSource::Api)]
    {
        assert_eq!(DecisionSource::named(name), expected);
    }
}

fn tool_call(run_id: &str) -> ApprovalRequest {
    ApprovalRequest {
        source_id: "crm".into(),
        operation: "delete".into(),
        info: OperationInfo { method: "DELETE".into(), source_name: "CRM".into(), ..OperationInfo::default() },
        params: object(json!({"id": 7})),
        plan: DestructivePlan {
            affected_rows: 2,
            targets: vec!["DELETE https://crm/7".into()],
            sample: vec![json!("7")],
            change_kind: carrier_datasources::ChangeKind::Write,
            details: Object::new(),
            rows_label: "row 7".into(),
        },
        workflow_id: "wf".into(),
        run_id: run_id.into(),
        agent_id: "agent".into(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_tool_call_waits_for_the_answer() {
    let f = fixture([]).await;
    let by = Reviewer { name: "Ann".into(), ..Reviewer::default() };
    for (approved, status) in [(true, "approved"), (false, "rejected")] {
        let answer = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let case = f.cases.find(object(json!({"status": "pending"}))).await.unwrap().remove(0);
            assert_eq!((case.surface, case.change_kind, case.affected_rows), (Surface::Mcp, ChangeKind::Write, 2));
            assert_eq!((case.agent_id.as_str(), case.endpoint.as_str()), ("agent", "DELETE https://crm/7"));
            f.service.decide(&case.id, approved, &by, "because").await.unwrap().unwrap().id
        };
        let approvals: &dyn Approvals = &*f.service;
        let (verdict, case_id) = tokio::join!(approvals.ask(tool_call("run-1")), answer);
        let expected = Verdict { case_id, approved, status: status.into(), reason: "because".into() };
        assert_eq!(verdict.unwrap(), expected);
    }
}

#[tokio::test]
async fn a_confirmed_try_run_names_who_confirmed() {
    let f = fixture([]).await;
    let (id, email) = ("u1".to_owned(), Some("ann@example.com".to_owned()));
    let subject = Subject {
        id,
        name: None,
        email,
        is_super_admin: false,
        team: None,
        roles: Default::default(),
        approvals: Default::default(),
    };
    let approvals: &dyn Approvals = &*f.service;
    let caller = Caller::User { subject, permissions: Default::default() };
    approvals.record_confirmed(tool_call("run-1"), &caller).await.unwrap();
    let case = f.only_case().await;
    assert_eq!((case.surface, case.status), (Surface::TryRun, CaseStatus::Approved));
    assert_eq!((case.decided_by_id.as_str(), case.decided_by_name.as_str()), ("u1", "ann@example.com"));
}
