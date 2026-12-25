# MASKL (Multi-Agent Session KLeaner)

MASKL is a Windows desktop app that lists the session data that Codex and Claude Code keep on your computer. It archives Codex sessions and permanently deletes the sessions of both that you select and confirm.

Download MASKL only from the [Releases page of this repository](https://github.com/krsticlazar/multi-agent-session-kleaner/releases). This guide was checked on 2026-12-24.

## What MASKL deletes

- Transcripts of the sessions that you select, with their subagents.
- Other local data that tests showed to belong to exactly those sessions, such as task lists, file history and debug logs.
- With a purge of a Claude Code project: also its memory, its typed prompts and its settings entry.

MASKL does not delete:

- Your project folders, code, repositories and worktrees, or anything that a session changed in them.
- `CLAUDE.md`, `AGENTS.md`, settings, credentials, plugins and skills. The one exception is the project's own entry in `.claude.json`, which a purge removes.
- Copies on the servers of OpenAI or Anthropic. Deleting local data is not proof that a server copy is gone. See "Delete on server".
- Your backups.

Some traces stay after every deletion. The sections "Codex" and "Claude Code" list the known ones. A deletion cannot be undone, MASKL makes no backup, and it does not overwrite the disk, so special tools may still recover deleted files. Copy what you want to keep to another folder first, as "Backup and restore" describes.

## Actions

Every action first shows a plan with the sessions, files, commands and known leftovers. The number of projects and sessions, and for a deletion the size, is shown at once. "What will happen?" opens the rest, with one line for each project, its number of sessions, size and newest activity near the top, so that a wrong selection stands out. Nothing is archived or deleted before you confirm it. Afterwards MASKL reads the storage again and reports each item, so a partial result is not shown as success.

To find sessions, filter the list by text, project, status, size and age. "Folder is missing" in the status filter finds the sessions of project folders that are gone, and a moved or renamed folder counts too. The age counts from the newest activity of a session and everything that is deleted with it. A folder on a drive that was not checked and an unknown date never match.

"No sessions left" in the status filter lists the Claude Code projects that still have a settings entry in `.claude.json` but no session on this computer, with the size of their memory. Open the details of one to purge what is left of it. MASKL found no sessions that ran in these folders. Worktrees are listed separately.

While a program runs that can have sessions open, a line above the list says so. The "?" button beside it names the program with its process ID, but never with its command line, which can hold a prompt. Close it and press "Check again". A plan that is blocked as a whole has the same button.

| Action | Codex | Claude Code |
| --- | --- | --- |
| Delete | Yes, with subagents. Works for archived sessions too, and archiving first is not needed. | Yes, with subagents. Project memory stays. |
| Delete all sessions, in the details of a project | Yes. The same as selecting every session of the project. | Yes. The same as selecting every session of the project. Project memory stays. |
| Purge (one project) | No such command. | Yes. Deletes all sessions and also project memory, typed prompts and the project's settings entry. Shared memory can stay, and the plan says so. Needs its own confirmation. |
| Delete on server, behind the "?" button at the top | Shows the steps and opens the provider's page. You delete there yourself, before you delete in MASKL. | Shows the steps and opens the provider's page. You delete there yourself, before you delete in MASKL. |
| Archive and Unarchive | Yes. Archiving only hides a session. It moves the session to Codex's archive, deletes nothing and frees no space. Unarchive moves it back. | No. MASKL found no command that archives a local session. |

## Codex

MASKL never edits Codex's files or databases. It runs Codex's own commands with the exact session ID:

- Delete: `codex --disable=plugins --no-daemon delete --force SESSION-ID`
- Archive: `codex --disable=plugins --no-daemon archive SESSION-ID`
- Unarchive: `codex --disable=plugins --no-daemon unarchive SESSION-ID`

### Where the data is

- Sessions: `sessions` and `archived_sessions` in the Codex folder. That is `%USERPROFILE%\.codex`, or the folder in `CODEX_HOME`.
- Databases: the `.sqlite` files in the same folder, or in the one that `sqlite_home`, `log_dir` or `CODEX_SQLITE_HOME` names.

### What a delete removes

- The session's transcript, a `.jsonl` or `.jsonl.zst` file. In the test with an image attached by `codex exec --image`, the only copy found was in the transcript and went with it. The image file itself stayed.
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

- A session that is open, and every session while the ChatGPT or Codex desktop app or a Codex background server runs. A server has no window: close the program that started it, such as an editor, or end it in Task Manager when nothing uses it.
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
- The prompts typed in this folder and in every folder below it, from `history.jsonl`. These can be prompts of other projects. The plan names the ones that MASKL knows.
- The project's entry in `.claude.json`: trust, history and MCP servers.

If another project shares the folder with the transcripts, its sessions and the shared memory stay. The plan says which case applies.

If the project folder is gone, nobody can see whether a Git worktree elsewhere still uses the memory. The plan then lists the memory files under "What will happen?" and needs its own confirmation for them, which you can give only after that list was in view.

The preview starts Claude Code, which can write a backup of its settings or change them. MASKL itself changes nothing before you confirm.

### Subagents

Subagents are deleted with their session. They cannot be deleted alone.

### Project memory

Deleting sessions keeps project memory. If a deletion takes all sessions of a project, the plan reminds you that a purge would also remove the memory, the typed prompts and the settings entry. Afterwards you find the project under "No sessions left", if `.claude.json` has an entry for it. Only "Purge" can remove it. The confirmation says above its buttons whether memory is kept or deleted.

### What stays after deleting a session

- `history.jsonl` keeps the full text of the prompts that you typed. Only a purge removes them.
- The session ID can stay in `.claude.json`, `debug\latest` and `plugins\store`, and after a crash in `sessions` until Claude Code starts again.
- A fork has its own copy of the conversation, which stays. It can lose the full text of large tool results, because only the source has those files.
- Pasted text, plans, shell snapshots and numbered scratch folders. MASKL cannot tell which session made them.
- Files with the session's ID in `uploads`, `image-cache` and `dev-mods`, and transcripts that Claude Code set aside, because no test proved whose they are.
- A `session-env\SESSION-ID` folder that is not empty.
- Usage reports and their data in `usage-data`, remote control logs in `child-logs` and feedback archives in `feedback-bundles` can stay. No test checked these places.

### What stays after a purge

- The session's folder in `%TEMP%\claude`, with its scratch files and pasted images.
- `session-env\SESSION-ID`.
- The session IDs in `plugins\store`.
- Shell snapshots, pasted text and plans can stay.
- Usage reports and their data in `usage-data`, remote control logs in `child-logs` and feedback archives in `feedback-bundles` can stay. No test checked these places.
- Files saved from a connector, in `connector-downloads`, can stay.
- Files with the session's ID in `uploads`, `image-cache` and `dev-mods`.
- Old copies of `.claude.json` in `backups`, which can name the project.
- Two empty files per session, which Claude Code adds to `state\deleted-transcripts`.
- Debug logs of other sessions, which can name the project.
- Prompts under another spelling of the path, such as other capital letters, can stay if no session and no settings entry uses that spelling. MASKL does not check this.
- If `history.jsonl` or `.claude.json` is in use, a part can stay. The result says what stays, and how to remove it with `claude purge`.

### What is blocked

- Every session and every purge while any Claude program runs, also in another project. MASKL cannot be certain which sessions it has open.
- A session with a background job record in `jobs`. Claude Code could start this session again. The reason names the folder of the record. After `claude stop ID`, `claude rm ID` removes the record and keeps the conversation, but it also removes a worktree that Claude Code made for the session if that has no uncommitted changes. Unpushed commits were not tested.
- A session whose transcript does not name a project folder. Claude Code left such a transcript when a test killed it right after the prompt.
- A purge of a Git worktree or of a subfolder of a repository, if it would also remove the main repository's settings entry.
- A purge of a folder if a project below it has sessions or its own memory. Delete or purge that one first.
- A purge that would remove memory which another known project shares. Claude Code uses one folder for names that differ only in special characters, such as `my-app` and `my_app`.
- Without sessions, also a purge that would remove the memory while a worktree of the repository has sessions, or while the project's drive is not ready.
- A purge if its preview lists anything that MASKL did not expect.
- A purge of a project that `.claude.json` lists under two spellings of its path, such as `d:/` and `D:/`.

### Official documentation

- [Claude Code's local files and claude purge](https://code.claude.com/docs/en/claude-directory)
- [Claude Code commands](https://code.claude.com/docs/en/cli-reference)
- [Background sessions and claude rm](https://code.claude.com/docs/en/agent-view)

## Backup and restore

MASKL makes no backup. To be able to bring a session back, copy these files to another folder before you delete. Close every Claude and Codex program first, both for the copy and for the restore. The copy holds the full text of your conversations, so keep it private. The copy still holds everything that you delete in MASKL, so delete it too when you no longer need it.

| Program | Copy |
| --- | --- |
| Claude Code | `projects`, `file-history`, `tasks` and `history.jsonl` from the Claude folder |
| Codex | `sessions`, `archived_sessions`, `session_index.jsonl` and every file with `.sqlite` in its name from the Codex folder |

If `sqlite_home` is set in Codex's `config.toml`, the databases are in that folder instead.

### Bring back one session

This is the safer way, because it leaves everything newer as it is. Copy only the files with the session's ID in their name, each to the place it came from:

- Claude Code: `projects\PROJECT\SESSION-ID.jsonl`, and the folders `projects\PROJECT\SESSION-ID`, `file-history\SESSION-ID` and `tasks\SESSION-ID`, if they exist.
- Codex: only the session's `.jsonl` file below `sessions`. Do not copy the databases. The session's entry in `session_index.jsonl`, which holds its name, does not come back. MASKL blocks the session until you resume it once.

Then resume it in its project folder with `claude --resume SESSION-ID` or `codex resume SESSION-ID`.

### Bring back everything

This replaces newer data with the state of the copy:

- What you added to a copied session after the copy is lost.
- A session that you started after the copy stays and can be resumed. For Claude Code, its prompts are lost from `history.jsonl`. For Codex, its name is lost, and MASKL blocks it until you resume it once.

For Codex, first move every current file with `.sqlite` in its name out of the Codex folder, also those that end in `-wal` and `-shm`. Only then copy the files back. Copying over the current databases can damage them: this happened in a test, because newer `-wal` files stayed next to the older databases.

### What was tested

Tested on 2026-12-24 with Codex 0.180.0 and Claude Code 2.1.358, disposable sessions and a local stand-in for the model: copy, delete one session in MASKL, copy back, resume. Both ways brought the conversation back. Not tested: a restore after a purge, of a deleted archived Codex session, of a Codex session with subagents, on another computer, or with the desktop apps.

## Delete on server

Do this first, before you delete in MASKL. You delete on the provider's page yourself: MASKL sends nothing to OpenAI or Anthropic and cannot see what they store.

### OpenAI: Codex chats

[Open archived chats on chatgpt.com](https://chatgpt.com/settings/archived-chats)

- [ ] Delete the chat on that page, if it is listed. Delete only that chat, the page can also list other ChatGPT chats. The page may not list Codex chats from this computer.
- [ ] If it is not listed, open the ChatGPT desktop app on the computer that holds the chat and archive the chat there. Then open Settings, Archived chats and select Delete next to it. If you do not have the app or the chat is not there, OpenAI's article names no other way, and MASKL can delete only the local data.
- [ ] Quit the app fully and press Refresh in MASKL. Delete what is still listed.

In the app, archiving stops a running chat and removes its scheduled task. Delete also takes attached side chats. Delete all can take every archived local chat on that computer. After a delete in MASKL you may no longer find the chat in the app.

OpenAI says that a chat deleted in the app is scheduled for permanent deletion from its systems within 30 days, with exceptions. It does not say this about the Codex command line, which is what MASKL uses.

Not confirmed: the steps in the app are from OpenAI's help article, read on 2026-12-23, and were not tried with a real chat. The article does not name the web page. Nothing shows that archiving in MASKL makes a chat appear there.

- [OpenAI: archive and delete Codex chats](https://help.openai.com/en/articles/20001333-archiving-and-deleting-codex-chats-in-the-chatgpt-app)

### Anthropic: Claude Code sessions

[Open privacy settings on claude.ai](https://claude.ai/settings/data-privacy-controls)

- [ ] Sign in with the account that you use in Claude Code and find "Delete sessions stored by Anthropic". If it is not there, search the settings for it.
- [ ] Press Delete only if the server copies of all your Claude Code sessions should go. It can also remove your Remote Control sessions from claude.ai/code.
- [ ] Check claude.ai/code for Remote Control and cloud sessions that remain. Delete those there, one by one.
- [ ] Come back to MASKL and delete the local data.

On 2026-12-22 the page said:

> Permanently delete Anthropic's server-side copies of your Claude Code sessions. Sessions stored locally on your computer aren't affected. Cloud sessions are managed separately.

Anthropic's data usage page, checked on 2026-12-23, names one Delete for the sessions that you ran on your computer with your claude.ai account, and no way to pick single ones.

If you delete nothing, Anthropic keeps the copies of Free, Pro, Max and Ultra accounts for 30 days, or 5 years when model improvement is on. Transcripts sent with /feedback are kept for 5 years. There are exceptions.

Not confirmed: what you see after pressing Delete, and which accounts have this option. The button was not pressed.

- [Anthropic: Claude Code data and retention](https://code.claude.com/docs/en/data-usage)
- [Anthropic: how long data is stored](https://privacy.claude.com/en/articles/10023548-how-long-do-you-store-my-data)
- [Anthropic: delete cloud sessions](https://code.claude.com/docs/en/claude-code-on-the-web#delete-sessions)

## Tested versions

| Program | Oldest tested | Newest tested |
| --- | --- | --- |
| Codex | 0.179.0 | 0.180.0 |
| Claude Code | 2.1.355 | 2.1.358 |

The tests ran on Windows 11 with the real programs, disposable sessions and a local stand-in for the model. The last full run was on 2026-12-24, with Codex 0.180.0 and Claude Code 2.1.358. Codex 0.179.0 passed the full run of 2026-12-23. Claude Code 2.1.355 passed the earlier tests of deletion and purge, not the last full run.

- A version newer than the newest tested one works only after you accept that it was not tested.
- An older or unknown version is blocked.
- The [changelog of Claude Code](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md) says that before 2.1.353 a purge could delete data of a project with a similar name.

## Limits

- The desktop apps may still list a session that was deleted. MASKL does not edit their private lists. No test ran with the desktop apps.
- Chinese, Japanese and Korean text shows as boxes. MASKL's fonts do not have these characters.
- MASKL needs `claude.exe` or `codex.exe` on PATH. It also finds both when installed with npm on x64. The npm install of Claude Code was checked only with test files, not with a real install. Other layouts behind `claude.cmd` or `codex.cmd` are blocked, also when another install is later on PATH.
- Any running Claude program blocks all Claude Code sessions. Close every window, and quit the desktop app fully.
- A Node.js or Bun program blocks them too if it may be Claude Code: it has "claude" in its arguments, or they cannot be read. Close that program.
- After you delete single sessions, `history.jsonl` still has their prompts, for both programs.
- A folder that has only memory or only prompts, without an entry in `.claude.json`, is not listed. If that file cannot be read, or if `.config.json` is in the Claude folder, MASKL lists no project without sessions and says why. Projects on network paths are not listed there either.
- MASKL knows a project with a similar name, which can share the memory, only from its sessions or its settings entry.
- A project without sessions cannot be purged if its path is too long for MASKL to find its data folder, about 200 characters.
- `--disable=plugins`, which keeps Codex from going online for plugins, was checked only with Codex 0.179.0 and 0.180.0.
- While one MASKL window deletes, do not make a plan in another one.
- Programs that run in WSL, in a container or on another computer are not seen. Do not delete while they use the same folder.
- Sizes are estimates before a deletion. Large batches can take minutes, because each item is checked before and after. The time left is a guess from the items that are done.
- Windows can show a SmartScreen warning when you start MASKL. It [warns about downloaded programs that are not well known](https://learn.microsoft.com/en-us/windows/security/operating-system-security/virus-and-threat-protection/microsoft-defender-smartscreen/), and MASKL has no code signing certificate.
- Put MASKL in a folder of its own, not in Downloads. Windows can load some system libraries from the folder of a program, so a harmful DLL file next to MASKL would run with it.

## Privacy and network use

- The update check is the only network use that MASKL starts itself. The section "Updates" says what it sends. MASKL has no account, telemetry or upload, and lists, archives and deletes sessions offline.
- A link in this guide, also one shown as a button, opens in your browser, and only when you click it.
- To list sessions, MASKL reads their files on this computer. It shows names, paths, dates and sizes, not conversations. It does not check project folders on network drives, because that would contact the server. A session name can be the text of your first prompt.
- `.claude.json` also has account data and can have secrets. MASKL takes only the project paths from it, and keeps and shows nothing else of that file.
- It keeps no log and no copy of deleted data. Results are gone when you close it, unless you copy them with "Copy results". The copy has the names of the sessions and can have their IDs and paths.
- It starts your installed `codex` and `claude` programs for the commands above and for their version. It turns off Codex's plugins and asks Claude Code to skip nonessential traffic and updates. What these programs send is up to them.

## Updates

MASKL asks GitHub once at each start whether there is a newer release. There is no setting to turn this off. Without a connection, or if anything goes wrong, MASKL says nothing and works as usual. It does not ask again until the next start.

- The check is one request to `api.github.com`. It sends the name and version of MASKL, such as `maskl/0.2.0`. As with every connection, GitHub sees your IP address. Nothing about you, your sessions or your projects is sent.
- If there is a newer release, "Update available" appears at the top. Nothing is downloaded until you press "Update & restart".
- An update downloads three files from the release on `github.com`, which sends the download on to GitHub's file servers: the program, a list of checksums and its signature.
- MASKL installs the program only if the signature is from the key of MASKL's maker and the checksum is right. The public key is part of MASKL.
- Then MASKL closes its other windows of the same file, puts the new version in its place and starts it. If the new version does not start, the old one comes back.
- An update does not start while any window of the same file archives, deletes or purges. While an update runs, no window starts such an action.
- MASKL must be in a folder that you can write to. Otherwise download the new version by hand.
- If the computer stops at the wrong moment of an update, the program can be missing or not start. The previous version is then next to it, with `.update-old` at the end of its name. Remove that ending.

## Command line

These print text. No command line option can delete. `--dump` changes nothing. `--plan` also runs `codex --version` or `claude --version`, and these programs may write files of their own: Codex can write small helper files to `tmp\arg0-windows` in its folder.

- `maskl --dump` lists the sessions without their names.
- `maskl --plan claude delete SESSION-ID` shows what a deletion would do. Run `maskl --plan` to see the other forms.

## Build and license

Build with Rust using `cargo build --release`. The executable is in `target/release/maskl.exe`.

MASKL is licensed under the MIT License. `THIRD-PARTY-NOTICES.txt` has the licenses of the code and fonts by others in the program. In MASKL they are in Information, under "Third-party notices".
