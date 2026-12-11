# Craft Anything: orchestrator with blinded workers and optional anonymization

Status: implemented on the `orchestrated` branch except the items left open below (11 December 2026).

## Summary and goals

Craft Anything gains a Lead orchestrator that splits a rebuild into steps and hands each step to a blinded Worker that does not know which product, project or request the work belongs to. The main aim is to stop the models from recalling existing implementations: when a model recognizes a known program, it tends to reproduce code it has seen in training or found online instead of deriving its own solution. A second aim is to reduce expectation bias in analysis.

Goals:

1. **Recall suppression.** A Worker sees only the technical problem: inputs, observed behaviour, constraints. It does not see names, branding or the purpose of the work that would let it match the task to known source code.
2. **Original solutions.** Workers derive behaviour from evidence (captures, measurements, test vectors), so the resulting code is designed for the problem rather than retrieved.
3. **A stronger clean room.** The separation required by `AGENTS.md` rule 23 (one party writes a behaviour specification, another writes code) is enforced by the software, not only by instructions.
4. **Optional anonymization.** An "Anonymized" switch, off by default. When on, identifiers in the material sent to Workers are replaced with stand-ins and mapped back in the results. When off, nothing is renamed; Workers still get only the leak-checked task package.
5. **Verifiable output.** Every Worker result is checked against evidence and test vectors, so blinding does not reduce correctness.

Non-goals: blinding is not used to hide authorization or purpose from a model in order to get past its refusals (see Safeguards), and it does not guarantee novelty; it only removes the cues that most strongly trigger recall.

## Current state in Craft Anything

Most of the parts exist; nothing yet splits work between models or limits what one model knows. Read at commit `b2581f5` (11 Dec 2026).

| Part | Where | State |
| --- | --- | --- |
| Roles `Lead`, `Worker`, `Reviewer`, `Builder`, `Extractor` | `crates/ai/src/lib.rs` (`Role`), `crates/ai/src/config.rs` (`backend_for`) | Configurable in Settings → AI → Roles; `Worker` and `Reviewer` are never called |
| Built-in agent loop | `crates/ai/src/agent.rs` (`AgentLoop`, `ToolHost`, `LoopConfig`) | One conversation per worker thread; tool selection by toolset |
| Starting extra agents | `AiHub::start_loop`, `start_builder`, `start_extractor`, `start_role` | Extractor is an existing second agent beside the builder |
| Tools from the AI layer | `crates/ai/src/rebuild/tools.rs` (`specs()`) | Precedent for registering `agent_*` tools without breaking the layer order |
| Rebuild workflow | `crates/ai/src/rebuild/mod.rs` (Study → Build → Check → Refine) | One builder conversation per step; the builder reads the capture directly |
| Parallel runs | `crates/ai/src/rebuild/runs.rs` (`RunSet`) | Up to `build.parallel` projects at once, not several agents in one project |
| Clean room | `crates/engine/src/clean_room.rs` (`TOOLS`) | Limits which tools run; does not limit what the builder is told |
| Subagents | `crates/ai/src/cli_agents/adapters.rs` | Claude Code's own `Agent` tool in Deep mode only; not controlled by Craft Anything |
| Evidence | `crates/evidence` | Records with confidence, coverage and limitations; usable as Worker citations |

The gap that matters for recall suppression: the builder's brief (`rebuild/brief.rs`) and the capture folder carry the target's name, address, visible text and the person's request, so the building model always knows what it is recreating.

## Architecture

```mermaid
flowchart LR
    subgraph knows["Knows the source"]
        person["Person<br/>request, approvals, decisions"] <--> lead["Lead<br/>sees request, target, capture<br/>writes spec and test vectors<br/>sends task packages<br/>merges results into app/"]
        lead -->|"app/"| check["Check<br/>replays test vectors, compares pages"]
        check -->|"differences"| lead
    end
    lead --> leak["Leak check<br/>denylist, then optional anonymization"]
    subgraph blind["Blinded workers"]
        wa["Worker A: analyse<br/>step folder only, no network"]
        wb["Worker B: implement<br/>code in its step folder"]
    end
    leak --> wa
    leak --> wb
    wa --> ret["Return check<br/>reverse mapping, contract and citations"]
    wb --> ret
    ret --> lead
```

Everything that crosses from the Lead to a Worker passes the leak check, and everything that comes back passes the return check. The Lead alone holds the request, the target and the anonymization map. A spec-only Builder is a Worker in `implement` mode; a Reviewer, when set, reads Worker results after the return check and before the merge.

## The task package

A Worker receives one task package and nothing else: no chat, no request, no project name, no address of the original. The Lead writes it; the app validates it before any Worker starts.

| Field | Content | Rule |
| --- | --- | --- |
| `problem` | The technical problem stated on its own: "given these inputs, produce output with these properties" | No product, brand, title, author or genre names; no "recreate", "clone" or "like X" |
| `known` | Facts already established, each with its evidence id | Only facts, no names of the source |
| `inputs` | Files copied into the step folder (measurements, extracted data, specs, test vectors) | Anonymized copies when anonymization is on |
| `questions` | What the report must answer | Phrased neutrally, not leading |
| `constraints` | Language, stack, limits, licence rules, "no network" | Always includes the clean-room rules |
| `interface` | Function signatures or file layout the result must fit | Pseudonymized names when anonymization is on |
| `report_format` | Required sections, ending with the contract | Fixed by the app |
| `mode` | `analyse` (read only) or `implement` (writes to its step folder) | Set by the Lead, checked by the app |

Rules for the `problem` text, enforced in three layers:

1. The Lead's instructions and the field's schema description say what may not appear.
2. A **leak check** in the app compares every field with a denylist built from the project: the target's name, domain, window titles, package ids, executable names, distinctive strings from the capture, and the person's request text. A hit sends the package back to the Lead with the matching terms.
3. Optionally, a **recognition probe**: before dispatch, a separate model is asked "Which existing product or project is this task from?" If it names the source with a stated confidence above a threshold, the package is rewritten or more of it is anonymized.

The statement that the material is owned by, or authorized for analysis by, the person is added by the app outside the brief, as in Harness for REA (ADR 0019). It contains no product details.

## Optional anonymization

Anonymization is one switch, "Anonymized" (`[ai.blind] anonymize`, off by default), and has effect only while blinded workers are on (`enabled`). When it is on, the material sent to each Worker has identifying tokens replaced with consistent pseudonyms; a private mapping reverses them in the Worker's results. When it is off, nothing is renamed: the leak check still refuses a package that names the source, so the Lead must write around names itself. The table below lists what the switch covers now (`names`) and a possible later extension to pictures and visible text (`names+content`), which would be a second switch, not a level of this one.

### What it replaces

| Level | Replaced | Example |
| --- | --- | --- |
| `names` | Product, company, domain, title, author, character and place names; package ids; executable and file names; class, function and symbol names from the original | `AcmeRaceCar` → `EntityB`, `example.com` → `site-1.test` |
| `names+content` | Also visible text, dialogue, logos and images (blurred or replaced with placeholders of the same size), colour palettes shifted by a fixed transform where colour is not the task | A title screen becomes a same-sized grey box labelled `image-07` |

Never replaced: numeric values, timings, sizes, protocol fields and file-format structure that the task depends on. Changing those would make the Worker's result wrong.

### How it works

1. **Collect terms.** From the project: target metadata, capture text, strings and symbols found by the study tools, the request text, and terms the Lead adds.
2. **Assign pseudonyms.** Stable per project (`EntityA`, `FunctionC`, `site-1.test`), category-preserving (a function stays a function), and with no semantic hint of the original.
3. **Rewrite copies.** Text files, JSON, captured layouts and extracted data are rewritten into the step folder; the originals are not touched. Binary inputs are not rewritten; a step that needs them must say so, and the leak check then flags it.
4. **Store the mapping** in the project folder (`blind/map.json`), readable only by the Lead and the app, never copied into a step folder.
5. **Reverse on return.** The Worker's report, contract and code go through the reverse mapping before the Lead sees them. Pseudonyms left in code (for example a type named `EntityB`) are renamed only if the person chooses, since the new names are themselves original.

### Limits

- **Structure can identify a work.** A level layout, a page structure or a well-known algorithm can be recognized without any names. Anonymization lowers the recognition rate; it does not make it zero. The recognition probe measures what is left.
- **Too much anonymization removes information** the Worker needs, for example a domain term that explains what a value means. The Lead should replace a name with a neutral description (`the score counter`) rather than a bare token where meaning matters.
- **Pictures** would be blurred or replaced only by the later `names+content` extension, and a Worker that must match visual style then gets measurements (sizes, spacing, colours) instead of the picture.

## Verification

Blinding is only useful if the result is still correct, so every Worker result is checked against the original's observed behaviour, not against the Worker's own claims.

1. **Evidence citations.** Each claim in an `analyse` report cites an evidence id, a file and line range, or an address. The app rejects a report whose citations point at nothing, and sends it back for correction up to twice.
2. **Contract.** Each report ends with a JSON contract: the functions or components it defines, their inputs, outputs and side effects, the constants it used with their source or marked as estimated, and the questions left open. The app validates the contract against a schema in the AI crate.
3. **Test vectors.** Pairs of inputs and the outputs the original produced, recorded during the Study step by the inspection tools (a page at three widths, a file decoded, a program run with given input). The Lead passes them to an `implement` Worker without saying where they came from. The Check step replays them against the new code and compares outputs: byte for byte for data, by the existing layout similarity for pages.
4. **Originality check.** For code, the Reviewer compares a blinded Worker's output with the output of an unblinded control run on a sample of steps, and records token-level similarity. This measures whether blinding changes what the models write. It is a measurement for maintainers, not a gate on each build.

The existing Refine loop is unchanged: measured differences go back, but to the Worker that owns the component, through a new task package.

## Isolation and execution

A Worker must not be able to find out what it is working on by looking around, so its environment is limited as tightly as its prompt.

| Control | Blinded Worker | Lead |
| --- | --- | --- |
| Working folder | `steps/<step-id>/` with copied inputs only; no path that contains the project or target name | Whole project |
| Toolsets | `Build` limited to its step folder; no `Core` study tools, no target tools, no `core_targets_list`, no evidence browsing | All, as now |
| Network | Off: no web search, no fetch, no package registry unless the Lead allows named packages | As now |
| Session memory | New conversation per task; no transcript or memory shared with the Lead or other Workers | Keeps the project memory |
| Agent program settings | Started with no user or project settings files, so a `CLAUDE.md` or memory left by another run is not read | As now |
| Model | `Role::Worker` backend; may differ from the Lead's | `Role::Lead` backend |

Execution:

- **First version: built-in agent loop only.** Workers run in `AgentLoop` through a new `AiHub::start_worker`, because Craft Anything controls every tool call there. Agent programs (Claude Code, Codex, ACP agents) follow later, since they read their own settings, history and folders, and each needs per-adapter work to blind.
- **Concurrency.** Up to `blind.parallel` Workers per project (default 2), on top of the existing `build.parallel` limit for projects. `analyse` Workers may run side by side; `implement` Workers run side by side only when their step folders and interfaces do not overlap.
- **Merging.** The Lead, or a spec-only Builder, takes `implement` results from step folders into `app/`. A Worker never writes to `app/`.
- **Budgets.** Each Worker's spending is charged to the build's existing limit (`rebuild/spending.rs`) and counted against `MAX_FAILED_BUILDS`. The Lead can give a task a smaller limit.
- **Feed.** Every Worker appears in the activity feed with its step id and its task package, so the person sees exactly what each blinded model was told.

## Safeguards

Blinding limits what a Worker knows about the source; it must never be used to hide from a model what it would need to judge whether a task is acceptable.

- **Authorization stays visible.** The app's own statement that the person owns or may study the material goes into every package, outside the brief. The Lead never invents ownership, authorization or purpose.
- **Questions about authorization go to the person.** A Worker can ask questions through `core_person_ask`. The Lead answers technical questions from what it knows, translated back into pseudonyms. Questions about ownership, permission or purpose always go to the person, unanswered by the Lead.
- **Refusals stop the step.** If a Worker declines a task, the step waits for the person: stop, skip, or choose a different technical approach. The Lead may not reword or further anonymize the same task to get it accepted. The app enforces this by marking a refused task's content hash and rejecting a new package for the same step until the person decides.
- **Clean room and Deep mode.** In Clean room, only material from tools in `clean_room::TOOLS` can enter a package, and anonymization runs on it like on any other input. In Deep mode, material from inside the original (decompiled code, page source) can enter a package only as behaviour descriptions and test vectors written by the Lead, never as copied code. This keeps `AGENTS.md` rule 23: the party that saw the original writes a specification; the party that writes code does not see the original.
- **Licences.** Workers have no network, so they cannot fetch code; their constraints name the project's licence and forbid reproducing third-party code from memory. The originality check reports, it does not prove; the person remains responsible for what they publish.
- **Secrets.** Anonymization mappings and task packages are written to the project folder after the journal's redaction (`crates/engine/src/journal.rs`), and are never sent to a backend other than the Lead's.

## Using it

1. Have an AI reached with an API key or a local server in Settings › AI: for example Anthropic with a Claude API key. The Worker role uses a local model if there is one, otherwise the Lead's AI; choose another in Settings › AI › Roles › Worker (`[ai.roles] worker`). Workers run that model on Craft Anything's own agent loop. A coding agent program (Claude Code, Codex) can't be a worker, even when it is signed in with an API key, because it brings its own tools, settings and memory.
2. Settings › Builds › Blinded workers: turn on "Use blinded workers"; turn on "Anonymize" to have names replaced rather than refused. In `config.toml`:

   ```toml
   [ai.blind]
   enabled = true
   anonymize = true
   parallel = 2
   ```

3. Start a build as usual. The builder leads: it sends steps with `rebuild_task_send`, collects them with `rebuild_task_result`, merges with `rebuild_task_merge`. From the CLI, the same tools run as `craft-anything-cli rebuild-task-send` and so on.
4. A step a worker declined waits for you: `craft-anything-cli rebuild-task-decide --json '{"task": "t003", "decision": "skip"}'` (`stop`, `skip` or `other_approach`).
5. Measuring: `rebuild_task_probe` on a package before sending it; a `control: true` run of the same step and `rebuild_code_compare` on the two tasks' `blind/tasks/<id>/out` folders.

## Implementation phases

Work happens on the fork's `orchestrated` branch ([teepean/craft-anything](https://github.com/teepean/craft-anything/tree/orchestrated)), which is at upstream commit `b2581f5`. Each phase is one or more PRs and leaves the app working; phase 1 changes no behaviour, and the whole feature stays behind a setting until phase 4.

### Phase 1: types and validation (no behaviour change)

- [x] `crates/ai/src/blind/mod.rs`: `TaskPackage` (with a `schemars` schema, unknown fields refused), `Mode`, `KnownFact`, and `TaskPackage::validate`
- [x] `blind/leak.rs`: `Denylist` from the project (name, web address host, program file name, multi-word and quoted names in the request) plus terms the Lead adds; `check(&TaskPackage) -> Vec<Leak>`. Window titles, package ids and capture strings are added by the Lead through `Denylist::add` until the study feeds them in (phase 2)
- [x] `blind/contract.rs`: `Contract` taken from the report's last ```json block; citations (evidence id, `path:start-end`, `path@0xaddress`) checked against existing evidence and the Worker's inputs
- [x] Settings `[ai.blind]` `enabled`, `parallel` and the `anonymize` switch in `crates/ai/src/blind/settings.rs`, off by default

### Phase 2: blinded Workers in the built-in loop

- [x] `AiHub::start_worker(entry, host, mode)` in `crates/ai/src/lib.rs`: our agent loop on the worker's host, with `LoopConfig::system`, a system prompt that names no project (`blind/worker.rs`)
- [x] `BlindHost` (`blind/host.rs`): its own tools only (`step_files_list`, `step_file_read`, and in implement mode `step_file_write`, `step_file_edit`, `step_command_run`), limited to a step folder outside the project (`<temp>/cany-steps/<id>`); links out of it refused; commands run with a cleared environment, home and temporary folders in the step folder, and web proxies pointed at an address nothing answers on. That last part is a barrier against habits, not a sandbox: a program that ignores proxies can still reach the network
- [x] Lead tools (`blind/tools.rs`, toolset `crew`): `rebuild_task_send`, `rebuild_task_status`, `rebuild_task_result`, `rebuild_task_stop`, `rebuild_task_merge`, `rebuild_task_decide`, `rebuild_terms_add`; offered to a builder only while blinded workers are on, and approved by a build like the Build tools
- [x] Each worker's own record (`blind/tasks/<id>/journal.jsonl`, scrubbed) and its task record (`task.json`: the package as it saw it, status, report, contract, files)
- [x] Worker costs added to the project's `usage.json`, so they count against its spending limit; a task isn't started once the limit is used up
- [ ] Worker lines in the build's activity feed and a feed view of each package in the app. Until then: `rebuild_task_status` and the files under `blind/tasks/`

### Phase 3: anonymization

- [x] `blind/anonymize.rs`: stand-ins `nym a`, `nym b`… for the project's terms, written in each name's own style (`AcmeRacer` → `NymA`, `acme_racer` → `nym_a`), longer names first; numbers and file structure untouched
- [x] `blind/map.json` in the project, never copied to a step folder (`rebuild_task_send` refuses inputs under `blind/`); reports, contracts and problems are put back before the Lead reads them; code keeps its stand-ins
- [x] Applied to every package (text fields, inline files, input names and text inputs) when the switch is on; binary inputs are copied as they are and their printable strings leak-checked
- [ ] Later, as a second switch: pictures and visible text (`names+content`), placeholders of the same size, measurements kept

### Phase 4: orchestrated rebuild

- [x] Lead mode: with blinded workers on, the builder's brief gets `blind::lead_brief` (split the build, write packages, merge, record test vectors, keep refusals with the person; in Deep mode, inside knowledge only as behaviour and vectors)
- [x] Test vectors: `rebuild_vectors_replay` saves `blind/replay.json` and `blind/vectors.json` and replays them byte for byte; every check round runs `VectorsCheck` when they exist
- [x] Refusal handling: a declined task blocks its step, whatever the next package says, until the person decides (`rebuild_task_decide`, refused for agent and MCP callers)
- [x] Settings › Builds › Blinded workers: "Use blinded workers", "Anonymize" and "Helpers at once" (`crates/ui-egui/src/settings_ui.rs`)
- [ ] Refine sending a measured difference to the worker task that owns the component: the Lead does this by hand now, with a new package for the step
- [ ] The Lead writing no app code itself is an instruction in its brief, not enforced by its tools (it needs build tools to wire parts together)

### Phase 5: measurement and agent programs

- [x] Recognition probe: `rebuild_task_probe` asks the Worker model, with no tools, where a package (as it would be sent) comes from, and says whether its guess names the source
- [x] Originality check: `rebuild_task_send` with `control: true` runs an unblinded control (never merged); `rebuild_code_compare` measures how alike two folders' code is (shared runs of 7 tokens, Jaccard)
- [ ] Blinded workers on agent programs (Claude Code, Codex, ACP agents): refused for now with a message naming why; each adapter needs its own settings, folder and tool limits before it can be blinded

## Testing

Tests follow `AGENTS.md` rules 27–32: they check behaviour, assert relations rather than chosen values, and live in each crate's `tests/it/main.rs`.

- **Leak check.** A package that contains the target's name, domain, a package id or the request text is rejected; the same package after anonymization passes. Fixtures use invented names only.
- **Reverse mapping.** Anonymize a set of files, then reverse the Worker's output: every pseudonym maps back, and no original term appears in any file inside the step folder.
- **Isolation.** Through a scripted `ToolHost`, as the existing `agent.rs` tests use: a Worker's call to a target tool, a path outside its step folder, or a network tool is refused.
- **Refusal.** A refused task followed by a reworded package for the same step is blocked until the person decides.
- **Contract.** A report with a citation to a missing evidence id is sent back; one with valid citations is accepted.
- **Hostile input.** Anonymization and leak checks are added to the crate's hostile-input sweep (rule 29): very long strings, invalid UTF-8 in captures, deeply nested JSON.
- **Live checks** (not in CI): one website and one small game rebuilt with and without blinding, recording the recognition probe's result, the originality similarity and the Check scores. These are the evidence for whether the feature does what it is for.

Checks per PR: `cargo xtask fmt`, `cargo test -p craft-anything-ai`, `cargo clippy -p craft-anything-ai --all-targets -- -D warnings`, `cargo xtask layers`, `cargo xtask locks`, `cargo xtask secrets`, and `cargo xtask tools` when tools are added.

## Open questions

- [ ] Does blinding produce measurably different code? The originality check in phase 5 should run before the feature is promoted beyond a setting.
- [ ] Should anonymization also rename symbols in the final code, or keep the Worker's original names? Proposed: keep them, since they are original work.
- [ ] Which model fills `Role::Worker` by default: a local model (current default in `backend_for`) or the Lead's? Local models are weaker at tool use (roadmap R5.4).
- [ ] Is a recognition probe worth its cost on every step, or only on the first package of a project?
- [ ] Name of the feature in the UI: it must not use another company's product names (rule 22). Proposed: "Blinded workers" and "Anonymize what workers see".
- [ ] Upstream: whether the maintainers want this as a roadmap item. Open an issue in storytold/craft-anything before the first PR, as rule 5 asks, after searching for related work.
- [ ] Crate placement: `crates/ai/src/blind/` keeps it in L5. If anonymization becomes reusable outside the AI layer, it may later move to storytold/craft-libs (rule 9).
