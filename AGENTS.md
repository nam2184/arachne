# Working on Arachne

For people and coding agents who change this repository. What Arachne does and how to use it is in [README.md](README.md).

## Where things are

- `crates/arachne-agents`: the runtime. Everything that does not draw belongs here, so that the terminal, editors and the desktop app share it.
- `crates/arachne-cli`: `arachne`, with `arachne chat` for people and `arachne acp` for editors and apps.
- `src-tauri`, `desktop`: the desktop app, its Rust and its React half.

## Build and test

```bash
cargo test -p arachne-agents -p arachne-cli
cargo build --release -p arachne-cli
cd src-tauri && TAURI_CONFIG='{"build":{"frontendDist":"icons"}}' cargo check   # the desktop app, without building its pages
```

On Windows 18 library tests fail and four hang (`sandboxed_{glob,read,write}_…` with a path outside the project). They expect Unix paths, `pwd` or `;`, or lists that have changed since. Compare with an untouched checkout before you look for the cause in your change, and leave the four out with `--skip`.

## What to know before you change something

**Conversations** are in `conversations/conversations.sqlite`, one row per message, so a save costs the same in a long conversation as in a short one. Several processes may write at once; do not add lock files. Older `<session>.json` files are read once, at the first use of their session, and stay on disk until it is deleted. What the model sees and what the user sees are two orders over the same rows: compaction empties the first and leaves the second.

**Nothing may block a worker.** `arachne acp` answers all chats of a client on two threads. Commands run through `tokio::process`, and git and long file work go through `spawn_blocking`. Host names are resolved by the guarded resolver in `ssrf.rs` as part of the request, never in a check before it.

**Stop means drop.** Every tool call races against the user's stop, and a stopped call is dropped. Its cleanup therefore belongs in `Drop`: `ProcessTree` ends a command with all it started, `Question` withdraws a permission question, and a stdio tool server that was cut off in the middle of a call is restarted at the next one.

**A provider is shared, a request is not.** Sessions use the same provider at the same time. Anything that belongs to one session, such as who runs its tools, travels in `LlmRequest`.

### Subagents

The model starts them with `task` and manages them with `tasks` (`tools/task.rs`).

- A subagent is a session in the database whose id starts with `task-`, with the session that started it as its parent. Lists of chats leave these ids out. The `subagents` table has its state and result.
- `explore` only reads and shares its parent's folder. `general` gets a worktree with everything its parent has, committed or not. Without git, or without a first commit, only readers may run in the background.
- Its work is committed on `arachne/session/<id>`. `refs/arachne/base/<id>` marks what the parent already has. Nothing is merged unless the parent's agent asks for it, and then either all files or none (git 2.40 or later). Deleting a chat removes the worktrees of its subagents, but keeps the branch of one whose work was not taken over.
- A result reaches the parent exactly once: as the result of the call, or from the database at the parent's next step. An agent that has answered stays in its turn while subagents work in the background, so a result wakes it. A new message from the user ends that wait at once.
- Stop ends the answer and the subagent it waits for, not those in the background. When only those are left, Stop ends them.
- At most `agent.max_subagents` run at once (4 unless `config.json` says otherwise); the others wait in order. A subagent cannot start subagents.
- One whose process ended is marked `interrupted` when its parent runs again. Its files are still in its worktree, and a message sets it to work again.

### The Agent Client Protocol

One `arachne acp` can serve all chats of a client. Folders, permissions, tool servers and stops are separate for each, and `tests/acp.rs` runs six at once. One process also shares the limit on subagents and the start-up time.

Memory hardly grows with the number of chats. The release build on Windows, with every chat receiving a short answer at the same time and no tools running, used 7 MB of its own memory with one chat, 8 MB with six and 13 MB with twenty (18, 19 and 23 MB with shared pages).

The price is that a crash takes every chat with it, because release builds use `panic = "abort"`. Everything up to the last finished step is saved, so the client can start Arachne again and open the sessions with `session/resume`. A client that cannot do that should start one process per chat.

A client that sends `clientCapabilities._meta.arachne.subagents: true` also gets the updates of subagents. They carry the subagent's own `sessionId`, and the chat it belongs to in `_meta.arachne.parentSessionId`. These methods work without it:

| Method | Parameters |
| --- | --- |
| `_arachne/subagents/list` | `sessionId` |
| `_arachne/subagents/stop` | `sessionId`, `subagentId` |
| `_arachne/subagents/message` | `sessionId`, `subagentId`, `message`; only while it runs |

`session/close` stops a chat together with its subagents.
