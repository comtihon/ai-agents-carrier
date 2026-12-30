// Where the UI's types and carrier disagree today. Listed, so that a new
// disagreement fails the check. Each is printed with its reason on every run.
// Remove an entry when the UI's type is corrected; do not add one to get green
// without saying which side is wrong.
const RUN = String.raw`(/runs\[\]|/groups\[\]/latest)?`;

export const KNOWN = [
  {
    problem: new RegExp(`^${RUN}/(current_step|error) must be string, is null$`),
    why: "WorkflowRun: carrier sends null for what is not set, the UI declares the field as optional only",
  },
  {
    problem: new RegExp(`^${RUN}/(plan|steps\\[\\]/output) must be object, is null$`),
    why: "WorkflowRun: carrier sends null for what is not set, the UI declares the field as optional only",
  },
  {
    problem: new RegExp(`^${RUN}/status must be equal to one of the allowed values: .*, is "rejected"$`),
    why: "WorkflowStatus of the UI lacks `rejected`: such a run gets a badge without colours",
  },
  {
    calls: ["fetchWorkflows"],
    problem: /^\[\]\/steps\[\]\/description must be string, is null$/,
    why: "WorkflowStepDefinition: carrier sends null for what is not set, the UI declares the field as optional only",
  },
  {
    problem: new RegExp(String.raw`^(\[\]|${RUN})/steps\[\]/type must be equal to one of the allowed values: .*, is "\w+"$`),
    why: "WorkflowStepDefinition of the UI names ten step types, carrier has more",
  },
  {
    calls: ["getRunTrace"],
    problem: /^\/langsmith_(run_id|url) must be string, is null$/,
    why: "RunTraceResponse: carrier sends null for what is not set, the UI declares the field as optional only",
  },
  {
    calls: ["getWorkflowRun"],
    problem: /^\/dynamic\/\w+\/jobs\[\]\/created_by must be equal to one of the allowed values: .*, is "meta"$/,
    why: "DynamicJob of the UI lacks the creator `meta`",
  },
  {
    calls: ["getWorkflowRun"],
    problem: /^\/dynamic\/\w+\/decisions\[\]\/kind must be equal to one of the allowed values: .*, is "answer"$/,
    why: "DynamicDecisionKind of the UI lacks `answer`",
  },
  {
    calls: ["createDefinitionRepo"],
    problem: /^\/webhook_secret must be string, is null$/,
    why: "DefinitionRepoCreated: null without a KMS key or WEBHOOK_SECRET; the UI then shows an empty secret to copy",
  },
  {
    calls: ["syncDefinitionRepo"],
    problem: /^\/ must have required property 'state'$/,
    why: "carrier answers with the repository, the UI (which ignores the answer) and docs/definition-repos.md say its status",
  },
];

/** The entry that covers `problem` of the function `name`, if any. */
export const knownFor = (name, problem) => KNOWN.find((k) => (!k.calls || k.calls.includes(name)) && k.problem.test(problem));
