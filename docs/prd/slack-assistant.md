# PRD: Slack Assistant (Slack archive + team summary + Q&A)

Status: ready for implementation
Date: 2026-11-30, revised 2026-12-03 (on-demand summaries; reuse review against the pr-reviewer and probe-jobs work)

## Problem Statement

I spend my day in Slack across many channels, private channels, DMs and group DMs. Two things are hard today:

1. **Reporting what my team did.** Every week I need a tech summary of what my team shipped, decided and got blocked on, to share with my manager or present at the all-hands. Building it by hand means scrolling through a week of channels and cross-checking GitHub, which is slow and misses things.
2. **Finding things that were said.** Questions like "what did we decide about the auth migration?" or "what did Ana ask me last week?" mean searching Slack by hand, and the answer is often spread across a thread, a DM and a PR.

OpenFang has a Slack integration, but it is a **bot**: it only sees channels it has been invited to and can never see my DMs. Nothing in OpenFang keeps a searchable record of my Slack conversations, so an agent would have to re-download the same messages from Slack for every request, under Slack's rate limits.

## Solution

Two parts:

1. **Slack archive service.** A background service in the OpenFang daemon. It connects to Slack **as me** through a dedicated Slack app with a user token, and keeps a local SQLite copy of every conversation I'm in up to date. It receives live events (new messages, thread replies, edits, deletes) and catches up on startup for anything missed while the daemon was down. Agents query the copy through new tools instead of calling Slack.
2. **Slack Assistant hand.** A hand whose agent I talk to in the OpenFang chat (desktop or dashboard). Everything is triggered by my chat messages; nothing runs on a timer.
   - **Team summary on request.** When I ask, it writes a team tech summary (by default for the previous Monday–Sunday) from the team's Slack activity plus the team's GitHub PRs. The summary has a short TL;DR for the all-hands and themed sections with links. It appears in the chat, and is sent to my Slack self-DM only when I ask.
   - **Q&A.** It answers my questions over the whole archive, citing a Slack permalink for every claim.

The process never posts to Slack as me except a DM to myself, and only when I ask for it.

## User Stories

### Setup and configuration

1. As the user, I want a ready-made Slack app manifest (user token, no bot user, socket mode, user events), so that I can create the Slack app in a few clicks.
2. As the user, I want the manifest to request only the scopes this feature needs (`channels:history`, `groups:history`, `im:history`, `mpim:history`, `channels:read`, `groups:read`, `im:read`, `mpim:read`, `users:read`, `chat:write`), so that the app has no more access than necessary.
3. As the user, I want to enable the archive with a `[slack_archive]` section in `config.toml`, so that it is configured the same way as other OpenFang features.
4. As the user, I want the Slack tokens (user token and app-level token) referenced by name and resolved like other OpenFang credentials (vault, then `~/.openfang/.env`, then the process environment), so that secrets never sit in the config file.
5. As the user, I want the daemon to refuse to start the archive and log a clear error when a token is missing or invalid, so that a misconfiguration never fails silently.
6. As the user, I want to list channel IDs to exclude from the archive, so that noisy or sensitive channels (e.g. #random, HR, legal) are never stored.
7. As the user, I want to configure the backfill window (default 30 days), so that I control how much history the first sync fetches.
8. As the user, I want to configure retention (default 365 days), so that messages older than a year are removed automatically.
9. As the user, I want the archive database in its own file under the OpenFang home directory, so that I can back it up, delete it or rebuild it without touching OpenFang's main database.
10. As the user, I want to activate the Slack Assistant hand from the Hands page, so that I get summaries and Q&A without writing an agent by hand.
11. As the user, I want to enter my team in a multi-line hand setting, one line per person (`Display Name | @slack-handle | github-login`), so that the list is easy to edit and people with different names in Slack and GitHub are matched correctly.
12. As the user, I want to list my team's Slack channels in the hand settings, so that the summary knows where team work is discussed.
13. As the user, I want to set the GitHub org to search for PRs in the hand settings, so that the summary includes code changes.
14. As the user, I want the hand to declare `gh` and a GitHub token as requirements, so that the Hands page tells me when either is missing and `gh` is authenticated when the agent runs it.

### Archive: ingestion

15. As the user, I want every new message in any conversation I'm in (public channels, private channels, DMs, group DMs) stored as it arrives, so that the archive is current.
16. As the user, I want thread replies stored with their thread parent, including replies to old threads, so that threads are complete.
17. As the user, I want an edited message to overwrite its stored text, so that the archive shows what was finally said.
18. As the user, I want a deleted message removed from the archive, so that retracted statements never reach a summary or an answer.
19. As the user, I want bot and integration messages (CI, deploys, GitHub and Jira notices) stored and tagged as bot messages with the bot's name, so that release signals feed the summary and can be filtered out of Q&A.
20. As the user, I want only metadata of shared files stored (name, type, permalink) plus any message text, so that the archive stays small and no file contents are copied to disk.
21. As the user, I want channels I join later to be picked up automatically, so that I never have to reconfigure the archive.
22. As the user, I want messages in excluded channels never written to disk, so that exclusion is a real privacy guarantee.
23. As the user, I want user IDs resolved to display names and cached, so that summaries and answers show names, not `U0123…` IDs.
24. As the user, I want a 30-day backfill on first start, so that Q&A and the first summary have history to work with.
25. As the user, I want the daemon to catch up on startup from each conversation's last-seen message, including new replies in recently active threads, so that downtime leaves no gaps.
26. As the user, I want the backfill and catch-up to respect Slack's rate limits (`Retry-After`), so that the sync never gets my token blocked.
27. As the user, I want the live connection to reconnect with backoff and drop duplicate events, so that dropped connections don't lose or duplicate messages.
28. As the user, I want messages older than the retention period deleted once a day, so that the archive doesn't grow forever.
29. As the user, I want ingestion errors logged with the conversation and message they concern, so that I can diagnose problems.

### Archive: status

30. As the user, I want an API endpoint showing archive status (connected or not, last event time, conversations tracked, message count, backfill progress, last error), so that I can see whether it is healthy.
31. As the user, I want the same status on the dashboard overview, so that I can check it without curl.

### Q&A

32. As the user, I want to ask questions about my Slack history in the hand's chat, so that I don't have to search Slack myself.
33. As the user, I want Q&A to search all archived conversations, including DMs and group DMs, so that answers cover everything I can see.
34. As the user, I want every claim in an answer to cite a Slack permalink, so that I can check the source.
35. As the user, I want the assistant to say it found nothing in the archive instead of guessing, so that I can trust its answers.
36. As the user, I want to filter questions by time, channel, person or thread (e.g. "in #payments last month", "what did Ana ask me"), so that I get precise answers.
37. As the user, I want the assistant to read whole threads when a match is inside one, so that answers have context.
38. As the user, I want bot messages excluded from Q&A by default but included on request, so that notification noise doesn't drown out answers.
39. As the user, I want the assistant to rephrase and retry keyword searches when the first one finds nothing, so that wording differences ("auth" vs "login") don't hide answers.

### Team summary

40. As the user, I want to ask for the weekly summary in the chat ("weekly summary") and get the previous Monday 00:00 – Sunday 23:59 (local time) by default, so that the common case needs no extra words.
41. As the user, I want to ask for other windows ("this week so far", "the last two weeks", "since Nov 10"), so that I can report on any period.
42. As the user, I want the summary built only from team channels and from team members' messages in shared channels, never from DMs or group DMs, so that private conversations never reach my manager.
43. As the user, I want the summary to include PRs opened and merged by team members in the configured GitHub org during the window, so that it shows what actually shipped.
44. As the user, I want Slack discussion and PRs on the same topic grouped together, so that each item tells the whole story.
45. As the user, I want the summary to start with a 3–5 bullet TL;DR, so that I can drop it onto an all-hands slide.
46. As the user, I want the body grouped by project or theme with sections Shipped, In progress, Decisions, Risks/blockers, Next week, so that my manager gets a structured report.
47. As the user, I want each item to link to its PRs and Slack threads, so that readers can dig in.
48. As the user, I want the summary to compare the previous saved summary's "Next week" plans with what was actually done, so that progress against plans is visible.
49. As the user, I want each summary saved (in the archive database and as a markdown file), so that I can read past summaries and the next one can compare against it.
50. As the user, I want to refine the summary in the chat ("shorter", "drop the infra section", "less technical") and have the refined version replace the saved one for that window, so that the saved copy is the one I actually shared.
51. As the user, I want the summary sent to my Slack self-DM only when I ask ("send it to my DM"), so that nothing is posted without my request.
52. As the user, I want the assistant never to post to any conversation other than my self-DM, so that nothing is sent on my behalf.
53. As the user, I want a clear note in the summary when a source failed (e.g. GitHub unavailable), so that I know it is incomplete.
54. As the user, I want past summaries listed through the API and visible on the hand's page, so that I can find older reports.

## Implementation Decisions

### Architecture

- **The sync runs at daemon level, separately from the hand.** The archive service is enabled by `[slack_archive]` in `config.toml` and starts from the kernel's background startup (`start_background_agents`, where the other long-running loops are started). It runs whether the hand is active or not. The hand only consumes the archive through tools.
- **Everything the hand does is triggered from chat.** The hand declares no schedules and no watches, and doesn't use the cron or schedule tools. The summary is produced when I ask for it in the hand's chat.
- **It uses its own Slack app with a user token.** The archive does not use the existing bot adapter's credentials. It uses a user token (`xoxp-`) for Web API calls and an app-level token (`xapp-`) for Socket Mode user events (`message.im`, `message.mpim`, `message.channels`, `message.groups`). The app has no bot user and token rotation is off. A manifest ships with the feature, modelled on the one in the test-laya reference project.
- **Ingestion combines live events with a catch-up pull.** Live Socket Mode events are the main source. On startup the service pulls history since each conversation's cursor, and re-reads threads whose latest reply is newer than the cursor. On first start it backfills the configured window. New conversations are found by listing my conversations periodically and when a membership event arrives.
- **Why the sync is daemon code and not a probe job.** The kernel now has LLM-free probe jobs (`CronAction::Probe`, `[[watches]]`), but they are built to *notice new items and wake an agent*. Each run returns at most 500 items within a 60-second timeout, the job remembers 2,000 seen IDs and stores no data. They can't hold a live Socket Mode connection, page through a backfill, or write to the archive. The sync therefore stays a daemon service. Probes remain the right tool for a future "wake me when someone asks me something" feature (see Out of Scope).
- **Search is keyword search (SQLite FTS5) plus filters.** FTS5 is already compiled in through rusqlite's `bundled` feature, so it needs no new dependency. Embeddings are out of scope for v1. The agent compensates by rephrasing queries in a loop.

### Modules

1. **Archive store** (deep module, in `openfang-memory`, with its own database file). Owns the archive SQLite file and its schema. It reuses the crate's existing SQLite conventions: opening with WAL and a busy timeout, an in-memory constructor for tests, and versioned migrations keyed on `user_version`. That migration pattern is copied for the new file, because the existing migration functions are wired to the main schema. Interface:
   - `apply(ArchiveEvent)`: upsert a message, apply an edit, delete a message, upsert a conversation, upsert a user.
   - `search(query, filters) -> Vec<MessageHit>`. Filters: time range, conversation IDs, conversation kinds, author IDs, thread, include bots. FTS-ranked, with a limit.
   - `thread(conversation, thread_ts)` and `messages(conversation?, time range, authors?)`.
   - `cursor(conversation)` / `set_cursor(conversation, ts)`.
   - `prune(older_than)`.
   - `save_summary(window, markdown)` (replaces any existing summary for the same window), `previous_summary(before)`, `list_summaries()`.
   - `status_counts()`.
   - Schema, at minimum: `conversations` (id, kind: channel|private|im|mpim, name, excluded flag, cursor), `messages` (conversation_id, ts, thread_ts, user_id, text, is_bot, bot_name, edited_ts, files metadata JSON, permalink), `users` (id, handle, display name, is_bot), an FTS5 index over message text kept in sync with `messages`, and `summaries` (window_start, window_end, created_at, markdown).
   - Excluded conversations are filtered at `apply` time, so excluded content is never stored.
   - Edits overwrite. Deletes are hard deletes.
2. **Slack event normalizer** (deep and pure, in `openfang-channels`). Turns raw Slack payloads (from both events and history API responses) into `ArchiveEvent`s. Handles: plain messages, thread replies, `message_changed`, `message_deleted`, `bot_message` and bot-authored messages, `file_share` (metadata only), and subtypes that should be skipped (joins and leaves, channel topic changes and similar). Live and pulled messages go through the same function, so both paths produce the same events.
   - The bot adapter's `parse_slack_event` is **not** reused as the normalizer. It drops deletes, bot messages and file shares, and mixes in bot-only logic (own-user filter, allowed channels, mention and thread tracking, slash commands).
   - Its timestamp and thread extraction and its DM / group-DM detection are lifted into helpers that both use.
3. **Slack Web API client** (deep, in `openfang-channels`, token-agnostic). A typed client: list my conversations, conversation history, thread replies, user info, permalink, open my self-DM (`conversations.open`) and post to it. Handles cursor pagination, `Retry-After` on HTTP 429 and Slack error codes, and returns typed errors.
   - Retry-After handling follows the existing pattern in the skills crate's marketplace client. The runtime crate's retry helper isn't reachable from `openfang-channels`.
   - The API base URL is a constructor parameter rather than the current constant, the same way the Telegram adapter takes `api_base_url`, so tests can point it at a stub server.
   - Lifted out of the bot adapter and shared with it: the display-name lookup and its cache (already token-agnostic), and `auth.test` validation.
   - Only the self-DM post writes. The client has no general "post to conversation" method for the archive's use. The existing `send_channel_message` / `channel_send` path is not reused, because it posts as the bot.
4. **Shared Socket Mode connection** (in `openfang-channels`). Extracted from the bot adapter at a clean seam: a function that takes the app token, an HTTP client and a shutdown receiver, and yields raw event payloads on a channel.
   - It covers getting the connection URL (`get_socket_mode_url`), connecting, reconnecting with backoff, acknowledging envelopes, handling `hello` / `disconnect` / close, and dropping duplicate envelopes (`is_duplicate_envelope`).
   - The bot adapter keeps all its own per-event handling: the App Home tab, event parsing, display names with the bot token, forwarding `ChannelMessage`s, and thread cleanup.
   - The bot adapter's behaviour and its existing tests must not change.
5. **Archive sync service** (kernel). Wires the Socket Mode stream and the client to the normalizer and the store. Runs startup catch-up and backfill, conversation discovery, exclusion and the daily retention prune. Keeps a status snapshot (connected, last event time, conversations tracked, message count, backfill progress, last error), following the shape of the channels' `ChannelStatus` and the reconnect/backoff bookkeeping in the extensions' `IntegrationHealth`.
6. **Configuration.** A new `slack_archive` section on the kernel config (struct field, `#[serde(default)]`, a `Default` impl entry, Serialize/Deserialize derives), with these fields:
   - `enabled`
   - `user_token_env`, `app_token_env`: credential names resolved with the kernel's `resolve_credential` (vault, then `.env`, then the process environment)
   - `db_path` (default: under the OpenFang home directory)
   - `exclude_channels`
   - `backfill_days` (default 30)
   - `retention_days` (default 365)

   Missing-token validation follows the existing per-channel token checks in config validation. The Slack tokens are **never** declared as hand requirements: the kernel exports a hand's `api_key` / `env_var` requirements to the agent's shell, and these tokens must stay with the daemon.
7. **Agent tools** (runtime). New built-in tools, reached through new `KernelHandle` methods with default implementations, following the existing pattern:
   - `slack_search`: query plus filters, returns hits with permalinks, author names and conversation names.
   - `slack_thread`: a full thread.
   - `slack_messages`: messages in a time range, optionally by conversation and authors.
   - `slack_dm_self`: post markdown to my own DM.
   - `slack_summary_save` / `slack_summary_previous` / `slack_summary_list`.
   Every tool returns a clear error when the archive is disabled.
8. **Textarea setting type** (hand framework). A new `HandSettingType` variant for multi-line values:
   - The settings form renders it as a `<textarea>`.
   - Settings resolution inserts it into the hand's prompt (the `## User Configuration` block) as an indented multi-line block, so line structure survives.
   - It is general-purpose, not specific to this hand.
9. **Slack Assistant hand.** A new bundled hand (`HAND.toml` + `SKILL.md`), registered in the bundled-hands list, with the bundled-hand count and the README/CONTRIBUTING hand counts updated.
   - tools: the Slack tools above, `shell_exec` (for `gh`), `file_write` (summary markdown) and `system_time`. No `schedule_*` or `cron_*` tools.
   - requires:
     - `gh` (binary).
     - A GitHub token as an `api_key` requirement, following pr-reviewer's `GH_TOKEN` declaration. Only declared requirement names reach the agent's shell, so `gh` has no token without it.
   - settings:
     - team members (textarea, `Name | @slack-handle | github-login` per line)
     - team channels
     - GitHub org
   - The skill prompt defines:
     - **The summary procedure:** default window and parsing of other windows; sources; the DM and group-DM exclusion; structure and TL;DR; plan-vs-done against the previous saved summary; a note when a source failed; saving, and replacing the saved copy after refinements; the self-DM only on request.
     - **The Q&A rules:** search the whole archive, cite permalinks, say "not found" rather than guess, filter bot messages by default.
   - It does not use the `hand-watch-` job-name prefix.
   - `[dashboard]` metrics show the last summary window and the number of saved summaries, so the hand page shows them without new UI.
10. **API and dashboard.** `GET /api/slack-archive/status`, `GET /api/slack-archive/summaries` and `GET /api/slack-archive/summaries/{id}`, registered in the router and implemented in the routes module like the existing status and channel-list endpoints. Archive status appears as a card on the dashboard overview page, following its existing stat-card pattern.

### Constraints

- The interactive CLI is not touched.
- Summary markdown files are written under the OpenFang home directory (e.g. a `slack/summaries/` folder), one per window, named by the window's start and end dates.
- Times are interpreted in the machine's local timezone.

## Testing Decisions

- **A good test checks external behaviour through a module's public interface:** given these Slack payloads or API responses, the store or tool returns these results. Tests never assert on internal SQL, private helpers or call order. Fixtures are realistic Slack JSON payloads.
- **Archive store:** in-memory SQLite. Insert, edit-overwrite, hard delete (also removed from search), thread assembly, FTS search with each filter (time, conversation, kind, author, bots on/off), exclusion at `apply`, cursors, retention prune, summary save/replace/previous/list. Prior art: the in-memory SQLite tests in `openfang-memory` (substrate, session, semantic).
- **Event normalizer:** a table of fixture payloads for each message subtype and its expected `ArchiveEvent`. Prior art: the `parse_slack_event` tests in the Slack bot adapter.
- **Slack Web API client:** run against the axum stub-server pattern already used in the Telegram adapter tests (scripted status and body responses with a hit counter, extended to send a `Retry-After` header). Covers pagination across cursors, 429 with `Retry-After`, Slack `ok:false` error codes, and confirms that only the self-DM write path exists. No new mock dependency.
- **Textarea setting type:** settings-resolution tests in the hands crate (prior art: the existing `resolve_settings_*` tests) check that a multi-line value keeps its lines in the prompt block.
- **Tools, hand and config:**
  - Tool input validation and output shape against a seeded store, plus the "archive disabled" errors.
  - The bundled hand parses with the expected tools, requirements (including the GitHub token), settings (including the textarea) and no watches. Prior art: `parse_pr_reviewer_hand`, `all_bundled_hands_parse` and `bundled_hands_count`.
  - `[slack_archive]` TOML deserializes with defaults and round-trips.
- **Not unit-tested:** the sync service and the Socket Mode extraction. The repository gate covers them: the existing bot adapter tests must still pass. So do the mandatory live integration tests: start the daemon with real tokens, verify the backfill fills the store, the status endpoint reports real counts, a live message appears in `slack_search`, an edit and a delete are reflected, the hand activates, a summary requested in chat is generated and saved, "send it to my DM" posts to my self-DM, and the overview card renders.
- **Gate:** `cargo build --workspace --lib`, `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` all pass.

## Out of Scope

- Scheduled or automatic summary generation. Summaries are produced only on request in the chat.
- Proactive notifications (e.g. "someone asked you a question"). This is a candidate follow-up: a `[[watches]]` HTTP probe against the archive's local API could wake the hand on new items.
- Embedding or semantic search (possible follow-up if keyword search misses too much).
- Downloading or indexing file contents.
- Posting anywhere other than my own self-DM, and posting there without my request.
- Linear, Jira or other sources beyond Slack and GitHub PRs.
- A separate non-technical all-hands version of the summary, and per-person breakdowns.
- Discovering team members from Slack user groups or GitHub teams.
- Keeping deleted messages, or a history of edits.
- Multi-workspace Slack support.
- Changes to the interactive CLI.

## Further Notes

- The test-laya project is a **reference only** (manifest, scopes, history-pulling approach) and will not run alongside OpenFang. If it ever did with the same Slack app, Socket Mode would split events between the two connections.
- The workspace may require Slack admin approval to install a user-token app with history scopes.
- If Slack's rate limits make a 30-day backfill slow, the backfill runs in the background and the status endpoint shows its progress. Q&A and summaries work on whatever has been archived so far.
- No existing code reads Slack history (`conversations.history` / `replies` / `list`, permalinks, opening a DM), and nothing uses FTS5 yet. The archive store, the normalizer and most of the Web API client are new code. The reuse is in the Socket Mode loop and duplicate-envelope handling, display-name lookup, credential resolution, config and validation patterns, SQLite conventions, the stub-server test pattern, hand requirements and dashboard metrics.
- Known framework gaps found during this review, not needed by this PRD because nothing here runs on a timer:
  - `AgentTurn` cron jobs still run while their hand is paused; only probe jobs check for a paused hand.
  - A hand's Paused status isn't saved, so after a restart a paused hand comes back Active.
