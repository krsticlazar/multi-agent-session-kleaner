# MASKL (Multi-Agent Session KLeaner)

A free, open-source Windows desktop app that lists and permanently deletes local OpenAI Codex and Claude Code sessions. It can also archive Codex sessions.

[![Rust](https://img.shields.io/badge/Built_with-Rust-000000?logo=rust)](https://www.rust-lang.org/)
[![Windows](https://img.shields.io/badge/Platform-Windows-0078D4)](https://www.microsoft.com/windows/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Latest Release](https://img.shields.io/github/v/release/krsticlazar/multi-agent-session-kleaner)](https://github.com/krsticlazar/multi-agent-session-kleaner/releases/latest)
[![LinkedIn](https://img.shields.io/badge/LinkedIn-krsticlazar-0A66C2)](https://www.linkedin.com/in/krsticlazar)

![Illustration of MASKL: select sessions, confirm the deletion, see the result](docs/images/hero.png)

## Download

**[Download the latest release for Windows](https://github.com/krsticlazar/multi-agent-session-kleaner/releases/latest)** (64-bit, tested on Windows 11)

1. Download the `.exe` file only from this page.
2. Put it in a folder of its own, not in Downloads. Windows can load some system libraries from the folder of a program, so a harmful DLL file next to MASKL would run with it.
3. Start it. There is no installer.

Windows SmartScreen can show a warning, because MASKL has no code signing certificate. The release notes explain how to compare the checksum first.

## How it works

The pictures show made-up data.

### 1. Choose what to delete

- Select the **Codex** or **Claude Code** tab.
- Browse sessions grouped by project, with their sizes.
- Filter by text, project, status, size or age. The status **Folder is missing** finds sessions of project folders that are gone, moved or renamed.
- Tick single sessions or whole projects and press **Delete**.

![Sessions of a project selected in MASKL](docs/images/step-1-choose.png)

### 2. Review and confirm

Nothing is deleted before you confirm it. Open **What will happen?** to see the sessions, files, commands and known leftovers.

![Confirmation of a deletion, with the button "What will happen?"](docs/images/step-2-confirm.png)

### 3. See the result

MASKL checks each item before and after it deletes it. The result shows how many sessions were deleted and the measured space freed. **Details** has the outcome of each item. A partial result is not shown as success.

![Result of a deletion, with the measured space freed](docs/images/step-3-result.png)

## Available actions

| Action | Codex | Claude Code | What it does |
|---|:---:|:---:|---|
| **Delete** | Yes | Yes | Permanently deletes the selected sessions and their subagents. |
| **Purge** | No | Yes | Permanently deletes all sessions of one project and more of its Claude Code data. |
| **Archive** | Yes | No | Hides a session without deleting it. |
| **Unarchive** | Yes | No | Moves an archived session back to the active ones. |

### Delete

- Keeps Claude Code project memory.
- For Codex, runs Codex's own delete command. MASKL never edits Codex's files or databases itself.
- For Claude Code, which has no documented command to delete one local session, removes the session's files itself.

### Purge

Only for Claude Code, one project at a time. It runs Claude Code's own `claude purge` command and needs its own confirmation. Besides all sessions of the project, it removes:

- Project memory. Subfolders and worktrees of a Git repository use the same memory and lose it too. If another project shares the data folder, the shared memory stays, and the plan says so.
- The prompts typed in the project folder and in every folder below it. These can be prompts of other projects.
- The project's entry in `.claude.json`: trust, history and MCP servers.

### Archive and Unarchive

Only for Codex. Neither action frees disk space. MASKL does not archive a session that has subagents or side chats.

## Safety

> [!WARNING]
> Delete and Purge are permanent. MASKL makes no backup and has no undo. Copy what you want to keep first, as [Backup and restore](docs/GUIDE.md#backup-and-restore) describes.

### Open sessions

MASKL blocks sessions that are or may be open:

- **Claude Code:** any running Claude program blocks all Claude Code sessions. Close them all first.
- **Codex:** an open session is blocked. The ChatGPT or Codex desktop app, or a Codex background server, blocks all Codex sessions while it runs.

MASKL does not see programs that run in WSL, in a container or on another computer. Do not delete while they use the same data.

### What MASKL does not delete

- Your project folders, source code, repositories and worktrees.
- `CLAUDE.md`, `AGENTS.md`, settings, credentials, plugins and skills. The one exception is the project's own entry in `.claude.json`, which Purge removes.
- Your backups.

### What can stay on the disk

Some traces stay after every deletion. For example, after Delete the prompts that you typed are still in `history.jsonl`, for both programs. The guide lists the known traces for [Codex](docs/GUIDE.md#what-stays) and [Claude Code](docs/GUIDE.md#what-stays-after-deleting-a-session).

MASKL does not overwrite the disk, so special tools may still recover deleted files.

## Server copies

MASKL deletes only data on your computer and sends no deletion request to OpenAI or Anthropic. If the server copies should go too, delete them yourself, before you delete in MASKL. The guide has [all steps and what is not confirmed](docs/GUIDE.md#delete-on-server).

### OpenAI Codex

- Open [archived chats in ChatGPT](https://chatgpt.com/settings/archived-chats) and delete the chat there, if it is listed. The page may not list Codex chats from your computer.
- If it is not listed, archive the chat in the ChatGPT desktop app, then delete it there in Settings, under Archived chats.

### Claude Code

- Open [Claude privacy settings](https://claude.ai/settings/data-privacy-controls) and find **Delete sessions stored by Anthropic**.
- Use it only if the server copies of all your Claude Code sessions should go. You cannot pick single ones, and it can also remove Remote Control sessions.
- Check [claude.ai/code](https://claude.ai/code) for cloud and Remote Control sessions that remain, and delete them there.

## Privacy

- MASKL reads your sessions on your computer. It has no account, telemetry or upload.
- MASKL itself goes online only for updates: it asks GitHub for a newer release at each start, and downloads one only when you press **Update & restart**.
- For some steps MASKL starts your installed `codex` and `claude` programs. What these programs send is up to them.

## Technical details

MASKL is written in [Rust](https://www.rust-lang.org/) with [egui](https://github.com/emilk/egui). Build it with `cargo build --release`.

The [guide](docs/GUIDE.md) has the commands, storage locations, blocked cases, [tested versions](docs/GUIDE.md#tested-versions) and [limits](docs/GUIDE.md#limits). The app shows the same text under Information.

## License

MASKL is released under the [MIT License](LICENSE). [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) has the licenses of the code and fonts by others.

## Disclaimer

MASKL is an independent project. It is not affiliated with, endorsed by or sponsored by OpenAI or Anthropic.
