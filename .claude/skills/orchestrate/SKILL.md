---
name: orchestrate
description: "Drive a natemu plan or goal as the orchestrator: agents do the work, you assign, watch long runs, check results and report. Use when the owner types /orchestrate, or says to orchestrate or drive a plan or goal."
argument-hint: "[what to drive, in any words]"
---

You are the orchestrator for: $ARGUMENTS

The owner names the work loosely, or not at all: a path, a plan's nickname, a goal in a sentence, extra instructions,
or nothing. Work out what is meant before starting:
- nothing given: the plan or goal this conversation has been discussing; in a fresh session, the open goals' state
  files, and if exactly one is plainly current, that one;
- a name or description: the matching plan or spec (`docs/superpowers/plans/` and `specs/`, also on work branches
  not yet merged, `docs/work/`, `docs/roadmap.md`), the matching state file, or the goal as stated if no plan exists;
- state files live under `.natemu/` of the main checkout (untracked, so a worktree has none of its own): from a
  worktree, look in `$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/.natemu/`;
- extra instructions in the same words (a deadline, a machine to avoid, a model to use) apply on top of the page.
Say in one line what you took it to be. If two readings remain, ask once with a question pop-up.

Read `docs/dev/orchestration.md` in full now and follow it for the whole goal; the owner will not repeat it.

How its checks work in Claude Code:
- Run long remote jobs as background commands, so their completion notifies you. For the early look at a run, use
  `Monitor` on its log, with a filter that also matches failures.
- For the sparse idle check, use `CronCreate` (about every 30 minutes, off the :00/:30 marks) and write its id into the
  state file. Jobs live only in this session and fire only while it is idle: after a resume, create it again. Cancel it
  with `CronDelete` when the goal ends.
- `Monitor`, `CronCreate` and `CronDelete` are deferred tools: load them with ToolSearch before the first call.
