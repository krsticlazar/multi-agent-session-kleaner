# MASKL (Multi-Agent Session KLeaner)

MASKL is a Windows desktop app that lists the session data that Codex and Claude Code keep on your computer. It archives Codex sessions and permanently deletes the sessions of both that you select and confirm.

MASKL is in development and has no release yet. This guide was checked on 2026-12-23.

## What MASKL deletes

- Transcripts of the sessions that you select, with their subagents.
- Other local data that tests showed to belong to exactly those sessions, such as task lists, file history and debug logs.
- With a purge of a Claude Code project: also its memory, its typed prompts and its settings entry.

MASKL does not delete:

- Your project folders, code, repositories and worktrees, or anything that a session changed in them.
- `CLAUDE.md`, `AGENTS.md`, settings, credentials, plugins and skills. The one exception is the project's own entry in `.claude.json`, which a purge removes.
- Copies on the servers of OpenAI or Anthropic. Deleting local data is not proof that a server copy is gone. See "Delete on server".
- Your backups.

Some traces stay after every deletion. The sections "Codex" and "Claude Code" list the known ones. A deletion cannot be undone, MASKL makes no backup, and it does not overwrite the disk, so special tools may still recover deleted files. Copy what you want to keep to another folder first.

## Actions

Every action first shows a plan with the sessions, files, commands and known leftovers. Nothing changes before you confirm it. Afterwards MASKL reads the storage again and reports each item, so a partial result is not shown as success.

| Action | Codex | Claude Code |
| --- | --- | --- |
| Archive selected | Yes. Moves a session to Codex's archive, and Unarchive moves it back. This is not deletion and usually frees no space. | No. MASKL found no command that archives a local session. |
| Delete selected | Yes, with subagents. Archiving first is not needed. | Yes, with subagents. Project memory stays. |
| Delete all its sessions (one project) | Yes. The same as selecting every session of the project. | Yes. The same as selecting every session of the project. Project memory stays. |
| Purge project data | No such command. | Yes. Also deletes project memory, typed prompts and the project's settings entry. Needs its own confirmation. |
| Delete on server | Guide only. You do it yourself. | Guide only. You do it yourself. |

## Codex

MASKL never edits Codex's files or databases. It runs Codex's own commands with the exact session ID:

- Delete: `codex --disable=plugins --no-daemon delete --force SESSION-ID`
- Archive: `codex --disable=plugins --no-daemon archive SESSION-ID`
- Unarchive: `codex --disable=plugins --no-daemon unarchive SESSION-ID`

### Where the data is

- Sessions: `sessions` and `archived_sessions` in the Codex folder. That is `%USERPROFILE%\.codex`, or the folder in `CODEX_HOME`.
- Databases: the `.sqlite` files in the same folder, or in the one that `sqlite_home`, `log_dir` or `CODEX_SQLITE_HOME` names.

### What a delete removes

- The session's transcript, a `.jsonl` or `.jsonl.zst` file.
- Its rows in Codex's databases, with the exceptions below.
- Its lines in `session_index.jsonl`.

Codex can also remove unused lock files of other sessions.

### Subagents and side chats

Codex deletes subagents, also nested ones, with their session. A side chat is a session of its own, so MASKL lists it in the plan and deletes it first. Another session in the same project folder is not touched. MASKL does not archive a session that has subagents or side chats, because that was not tested.

### Project memory

Codex may keep memories that it made from a session. Whether it removes them was not proven.

### What stays

- `history.jsonl` keeps the full text of the prompts that you typed.
- Deleted text can stay readable in the `.sqlite` and `.sqlite-wal` files.
- Rows in `turn_metadata_1.sqlite` stayed in 5 of 41 deletions in the first tests. One row about the deletion can stay in the logs database.
- An entry with the session ID in `tui-thread-reference-capabilities`.

### What is blocked

- A session that is open, and every session while the ChatGPT or Codex desktop app or a Codex server runs.
- A session whose history another session, a fork, still uses. Delete the fork first.
- A session for which the files and the databases disagree.

### Official documentation

- [Codex commands](https://learn.chatgpt.com/docs/developer-commands?surface=cli)
- [Codex environment variables](https://learn.chatgpt.com/docs/config-file/environment-variables)

## Claude Code

Claude Code has no documented command that deletes one local session. `claude rm` only removes a background session from a list and keeps the transcript, so MASKL never uses it. For single sessions MASKL deletes the files itself: only files from the plan, one by one, then their folders once they are empty. For a purge it runs Claude Code's own command:

- Preview: `claude purge PROJECT-FOLDER --dry-run`
- Purge: `claude purge PROJECT-FOLDER --yes`

### Where the data is

The Claude folder is `%USERPROFILE%\.claude`, or the folder in `CLAUDE_CONFIG_DIR`. Temporary files are in `%TEMP%\claude`, or in `claude` below the folder in `CLAUDE_CODE_TMPDIR`.

### What deleting a session removes

- `projects\PROJECT\SESSION-ID.jsonl`, the transcript.
- `projects\PROJECT\SESSION-ID`, with subagents and large tool results.
- `file-history\SESSION-ID` and `tasks\SESSION-ID`.
- `debug\SESSION-ID.txt`.
- `session-env\SESSION-ID`, if it is empty.
- `%TEMP%\claude\HASH\SESSION-ID`.

### What a purge removes

- The transcripts, task lists, file history and debug logs of every session of the project.
- The project's memory. In a Git repository, subfolders and worktrees use the same memory and lose it too.
- The prompts typed in this project, from `history.jsonl`.
- The project's entry in `.claude.json`: trust, history and MCP servers.

If another project shares the folder with the transcripts, its sessions and the shared memory stay. The plan says which case applies.

### Subagents

Subagents are deleted with their session. They cannot be deleted alone.

### Project memory

Deleting sessions keeps project memory. Only a purge can remove it.

### What stays after deleting a session

- `history.jsonl` keeps the full text of the prompts that you typed. Only a purge removes them.
- The session ID can stay in `.claude.json`, `debug\latest` and `plugins\store`.
- Pasted text, plans, shell snapshots and numbered scratch folders. MASKL cannot tell which session made them.
- Files with the session's ID in `uploads`, `image-cache` and `dev-mods`, and transcripts that Claude Code set aside, because no test proved whose they are.

### What stays after a purge

- The session's folder in `%TEMP%\claude`, with its scratch files and pasted images.
- `session-env\SESSION-ID`.
- The session IDs in `plugins\store`.
- Shell snapshots and pasted text.
- Files with the session's ID in `uploads`, `image-cache` and `dev-mods`.
- Old copies of `.claude.json` in `backups`, which can name the project.
- Two empty files per session, which Claude Code adds to `state\deleted-transcripts`.
- Debug logs of other sessions, which can name the project.

### What is blocked

- Every session while any Claude program runs, also in another project. MASKL cannot be certain which sessions it has open.
- A session with a background job record in `jobs`.
- A purge of a Git worktree, because it would also remove the main repository's settings entry.
- A purge if its preview lists anything that MASKL did not expect.

### Official documentation

- [Claude Code's local files and claude purge](https://code.claude.com/docs/en/claude-directory)
- [Claude Code commands](https://code.claude.com/docs/en/cli-reference)
- [Background sessions and claude rm](https://code.claude.com/docs/en/agent-view)

## Delete on server

MASKL sends nothing to OpenAI or Anthropic and cannot see what they store. These are steps that you do yourself. Tick them off as you go. MASKL forgets the ticks when it closes.

If you want both, delete on the server first and on this computer second. The way through the OpenAI app needs the chat on this computer. After a local delete you may no longer find it there.

### OpenAI: Codex chats in the ChatGPT app

Not confirmed: these steps come from OpenAI's help article, read on 2026-12-23. The makers of MASKL have not seen these screens with a chat in them. Names and places can differ.

Do this before you delete the session in MASKL.

- [ ] Open the ChatGPT desktop app on the computer that holds the chat.
- [ ] Let running work finish. Archiving stops a running chat and removes a scheduled task attached to it.
- [ ] Point at the chat and select Archive chat, directly or in the menu with three dots.
- [ ] Open Settings, then Archived chats.
- [ ] Find the chat and select Delete next to it. Read the warning: attached side chats are deleted too.
- [ ] Do not use Delete all, unless you want to delete every archived local chat on this computer.
- [ ] Quit the app fully, open MASKL and press Refresh. Delete what is still listed, if you want it gone.

OpenAI says that a chat deleted this way is scheduled for permanent deletion from its systems within 30 days, with exceptions for data that is no longer linked to your account and for security, safety or legal duties. It does not say this about deleting with the Codex command line, which is what MASKL uses.

- [OpenAI: archive and delete Codex chats](https://help.openai.com/en/articles/20001333-archiving-and-deleting-codex-chats-in-the-chatgpt-app)

### Anthropic: Claude Code sessions

On 2026-12-22 the page Settings, Privacy on claude.ai showed this, with a Delete button:

> Delete sessions stored by Anthropic

> Permanently delete Anthropic's server-side copies of your Claude Code sessions. Sessions stored locally on your computer aren't affected. Cloud sessions are managed separately.

Not confirmed: whether you can choose single sessions after pressing Delete. The text reads as if it covers all your Claude Code sessions. The button was not pressed. It is also not confirmed which accounts have this option.

The page says that local sessions are not affected, so the order should not matter here. That was not tested. If you are unsure, do this before you delete in MASKL.

- [ ] Sign in to claude.ai with the account that you use in Claude Code.
- [ ] Open Settings, then Privacy, and find "Delete sessions stored by Anthropic". If it is not there, search the settings for it.
- [ ] Press Delete only if you accept that it can remove the server copies of all your Claude Code sessions. It can also remove your Remote Control sessions from claude.ai/code. Read the next window before you confirm.
- [ ] Check claude.ai/code for Remote Control and cloud sessions that remain. Delete those there, one by one.
- [ ] Come back to MASKL to delete the local data.

How long Anthropic keeps data depends on your plan and privacy settings, and there are exceptions.

- [Claude privacy settings](https://claude.ai/settings/data-privacy-controls)
- [Anthropic: Claude Code data and retention](https://code.claude.com/docs/en/data-usage)
- [Anthropic: how long data is stored](https://privacy.claude.com/en/articles/10023548-how-long-do-you-store-my-data)
- [Anthropic: delete cloud sessions](https://code.claude.com/docs/en/claude-code-on-the-web#delete-sessions)

## Tested versions

| Program | Oldest tested | Newest tested |
| --- | --- | --- |
| Codex | 0.179.0 | 0.179.0 |
| Claude Code | 2.1.355 | 2.1.357 |

The tests ran on Windows 11 with the real programs, disposable sessions and a local stand-in for the model. The last full run was on 2026-12-23, with Codex 0.179.0 and Claude Code 2.1.357. Claude Code 2.1.355 passed the earlier tests of deletion and purge, not the last full run.

- A version newer than the newest tested one works only after you accept that it was not tested.
- An older or unknown version is blocked.
- The [changelog of Claude Code](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md) says that before 2.1.353 a purge could delete data of a project with a similar name.

## Limits

- The desktop apps may still list a session that was deleted. MASKL does not edit their private lists. No test ran with the desktop apps.
- Chinese, Japanese and Korean text uses the fonts of Windows. If Windows does not have such a font, that text shows as boxes.
- MASKL needs `claude.exe` or `codex.exe` on PATH. It finds Codex installed with npm on x64, but not Claude Code that runs through `claude.cmd`.
- Any running Claude program blocks all Claude Code sessions. Close every window, and quit the desktop app fully.
- After you delete single sessions, `history.jsonl` still has their prompts, for both programs.
- `--disable=plugins`, which keeps Codex from going online for plugins, was checked only with Codex 0.179.0.
- Programs that run in WSL, in a container or on another computer are not seen. Do not delete while they use the same folder.
- Sizes are estimates before a deletion. Large batches can take minutes, because each item is checked before and after.
- Windows can show a SmartScreen warning when you start MASKL. It [warns about downloaded programs that are not well known](https://learn.microsoft.com/en-us/windows/security/operating-system-security/virus-and-threat-protection/microsoft-defender-smartscreen/), and MASKL has no code signing certificate.
- Put MASKL in a folder of its own, not in Downloads. Windows can load some system libraries from the folder of a program, so a harmful DLL file next to MASKL would run with it.

## Privacy and network use

- The update check is the only network use that MASKL starts itself. The section "Updates" says what it sends. MASKL has no account, telemetry or upload, and lists, archives and deletes sessions offline.
- A link in this guide opens in your browser, and only when you click it.
- To list sessions, MASKL reads their files on this computer. It shows names, paths, dates and sizes, not conversations. It does not check project folders on network drives, because that would contact the server. A session name can be the text of your first prompt.
- It keeps no log and no copy of deleted data. Results are gone when you close it.
- It starts your installed `codex` and `claude` programs for the commands above and for their version. It turns off Codex's plugins and asks Claude Code to skip nonessential traffic and updates. What these programs send is up to them.

## Updates

MASKL asks GitHub once at each start whether there is a newer release. There is no setting to turn this off. Without a connection, or if anything goes wrong, MASKL says nothing and works as usual. It does not ask again until the next start.

- The check is one request to `api.github.com`. It sends the name and version of MASKL, such as `maskl/0.1.0`. As with every connection, GitHub sees your IP address. Nothing about you, your sessions or your projects is sent.
- If there is a newer release, "Update available" appears next to Information. Nothing is downloaded until you press "Update & restart".
- An update downloads three files from the release on `github.com`, which sends the download on to GitHub's file servers: the program, a list of checksums and its signature.
- MASKL installs the program only if the signature is from the key of MASKL's maker and the checksum is right. The public key is part of MASKL.
- Then MASKL closes its other windows of the same file, puts the new version in its place and starts it. If the new version does not start, the old one comes back.
- An update does not start while any window of the same file archives, deletes or purges. While an update runs, no window starts such an action.
- MASKL must be in a folder that you can write to. Otherwise download the new version by hand.
- If the computer stops at the wrong moment of an update, the program can be missing or not start. The previous version is then next to it, with `.update-old` at the end of its name. Remove that ending.

## Command line

These print text and change nothing. No command line option can delete.

- `maskl --dump` lists the sessions without their names.
- `maskl --plan claude delete SESSION-ID` shows what a deletion would do. Run `maskl --plan` to see the other forms.

## Build and license

Build with Rust using `cargo build --release`. The executable is in `target/release/maskl.exe`.

MASKL is licensed under the MIT License. `THIRD-PARTY-NOTICES.txt` has the licenses of the code and fonts by others in the program. In MASKL they are in Information, under "Third-party notices".
