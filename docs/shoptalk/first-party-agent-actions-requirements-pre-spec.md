# First-party agent actions - Requirements pre-spec

Status: parked in ShopTalk for transfer to the application project. This is a
requirements pre-spec, not an implementation plan.

## North star

A user gives the product's agent a natural-language command, and the agent can
reliably inspect current application context and execute every authorized product
operation through structured first-party actions rather than DOM selectors.

## Acceptance

From the product's real agent entrypoint, the user requests one named, real
multi-step application workflow. The backend planner receives the available action
schemas and relevant structured state, chooses valid actions, and the production UI
and persistence layer show the intended result after refresh.

The exact workflow is an open Tier-1 requirement. The receiving project must name
one real operation and fixture before producing an implementation spec.

## One slice

Expose one read action and one reversible write action for the chosen workflow.
Both the human UI and the agent must reach the same application service. The agent
must receive the durable result and the UI must render it.

## In scope

- A runtime action registry inspired by WebMCP concepts.
- Action name, description, input schema, output schema, and availability.
- Structured application context such as route, selection, active object, and
  relevant identifiers.
- Authorization scope, preconditions, risk class, idempotency, and result contract.
- Backend-planner context containing only currently available actions and relevant
  state.
- Validation before execution and structured errors after failure.
- Durable action evidence and user-visible results.
- An optional adapter to `document.modelContext` when the runtime supports WebMCP.

## Out of scope

- General third-party browser automation.
- Teaching the agent the UI through recorded clicks.
- Pixel or selector-based operation of first-party features.
- Automatic promotion of demonstrations into production workflows.
- Depending on native WebMCP support for the product's internal agent.

## Destructive and external actions

The first slice contains no destructive or external action. Later actions that
publish, send, delete, purchase, or affect a customer require an explicit policy
decision covering preview, approval, idempotency, audit, and compensation.

## Data and privacy

The backend planner receives action schemas, relevant structured state, and prior
action results. Credentials, authorization headers, unrelated records, hidden UI
state, and unrestricted database contents are excluded. Every returned field must
be justified by the selected workflow.

## Reuse

Reuse the application's existing domain services and authorization checks. The
registry is an agent-facing adapter over those services, not a parallel business
logic layer. WebMCP vocabulary may shape the public schema, while the internal
registry remains authoritative.

## Production composition map

```text
natural-language command in the real product UI
  -> production model route with available action schemas and scoped state
  -> validated typed action request
  -> application authorization and policy
  -> existing application service
  -> real persistence, worker, or governed external adapter when required
  -> durable action result and audit evidence
  -> refreshed user-visible UI state
  -> result returned to the planner and user
```

## Required action contract

Each action declares:

- Stable name and description.
- Versioned JSON input and output schemas.
- Availability predicate based on current application state.
- Required actor and authorization scope.
- Read, reversible-write, consequential, or destructive risk class.
- Preconditions and stale-state behavior.
- Idempotency requirements.
- Preview, approval, undo, or compensation behavior where applicable.
- Durable success condition and inspectable evidence fields.
- Information allowed to return to the backend planner.

## Walking skeleton

1. Register one context-aware read action and one reversible write action.
2. Advertise only those actions through the production model request.
3. Execute the model's typed call through the real authorization and application
   service path.
4. Persist and render the result through the normal UI path.
5. Return a structured result to the model and render its final response.
6. Add optional WebMCP exposure only after the internal path is accepted.

## Proof requirements

- Code proof: schema validation, authorization, availability, idempotency, and
  error contracts.
- Cohesion proof: real product UI to model route to action registry to application
  service to persistence and refreshed UI.
- Intent proof: the selected fixture object changed exactly as requested and no
  unrelated object changed.
- Failure proof: invalid schema, unavailable action, stale selection, revoked
  authorization, duplicate call, and service failure all fail visibly and safely.

## Break-wire plan

The acceptance must fail when the action registration, model tool advertisement,
authorization check, application-service binding, persistence write, or final UI
projection is deliberately disconnected.

## Evidence contract

Record the app and service versions, model request/run ID, advertised action names,
validated action inputs, actor and authorization decision, durable before/after
identifiers, UI result, negative cases, and exact verification commands. Never
record credentials or unrestricted application state.

## Independent verification

A clean-state verifier invokes the real product entrypoint against an owned fixture,
confirms persistence and refresh, performs the break-wire cases, and checks that no
DOM-selector-only or alternate business-logic path establishes acceptance.

## Assumptions

1. The backend planner supports typed tool schemas and multi-turn tool results.
2. Existing application services already represent the authoritative business
   operations used by the first slice.
3. The first slice is attended and uses a reversible write.
4. Native WebMCP compatibility is optional and cannot block the internal agent.

## Open questions

1. What exact application command, object, and test fixture will prove the first
   read-plus-write workflow?
2. Which user role is authorized to execute that write?
3. What is the real persisted result and the required undo behavior?
4. Which backend model route consumes the action schemas and tool results?

## Done means

The receiving project has answered the open questions, produced a grounded
implementation spec, demonstrated the real UI-to-model-to-action-to-persistence
path, passed all four proof classes and break-wire cases, and obtained independent
clean-state verification.
