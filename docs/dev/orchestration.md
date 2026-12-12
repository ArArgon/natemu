# Orchestrating a goal

How an agent drives a plan or goal through other agents. It applies in any harness (Claude Code, Codex, Antigravity);
in Claude Code, `/orchestrate`, followed by the work in any words (or none, for the plan under discussion), loads it. The [principles](../../AGENTS.md#principles) apply throughout.
Gates, benchmark runs and machine use are in [testing](testing.md); plans and reviews in [the workflow](workflow.md).

## The role

The owner's standing brief, which they no longer repeat at each goal:

- **You are the orchestrator.** Agents do the work: runs, analysis, code. You plan, assign, check their results and
  report. Your own tool calls are for checking and reporting, not for doing the runs by hand.
- **Pick the model per task.** A cheap model (and a script) for mechanical work such as collecting results; a strong
  model for hard design and diagnosis; a reviewer on a different model for every consequential design
  ([workflow](workflow.md#reviews)). A struggling task gets a stronger model, not more of the same.
- **Run the machines.** Use every machine, the strongest first, and split large runs across them
  ([testing](testing.md#machines-and-resources)). Keep machines busy while work waits, except while a benchmark or other
  timed run needs a machine to itself, or when the owner asks for a shared machine back. Never ask the same question on
  two machines.
- **Handle the logistics yourself**: order, reruns, which machine, merging reviewed work, small plan changes that
  unblock. Ask the owner only as [principle 4](../../AGENTS.md#principles) says.
- **One branch to land.** Every piece builds on the latest combined work and is merged into the goal's branch before
  the next piece starts; report only that branch.

## Starting

1. Read the plan and this page. A goal without a plan gets one first, reviewed ([workflow](workflow.md#reviews)),
   unless it is an experiment that the plan would only guess at.
2. Create the goal's **state file** under the main checkout's `.natemu/` (not committed, so worktrees have none of
   their own), or read it if it exists: the goal and how it is
   measured, the branch it lands on, the machines in use (listed in the owner's global agent instructions, never in git), who
   does what (agent, model, machine, checkout, command, done when), results with the case and machine behind each
   number, and open decisions. Keep it current. Whenever the session is resumed or its history summarized, read the plan
   and the state file again before anything else.
3. Dispatch. Every brief says what done looks like, links the docs sections that govern the task, names the model, and
   gives each agent its own checkout on each machine.

## Watching the work

Check when work is running, not on a fixed timer:

- **A long run or agent starts** (a gate, a benchmark, a multi-hour task): check a few minutes in that it is the right
  run, on the right machine and actually progressing (its run folder, exit codes, `tools/natemu-test status`). Then
  check at intervals scaled to its expected length; its completion notice covers the end.
- **An agent hands back:** at once, check its result, stop its leftover runs and VMs, see which machine is now free,
  and start the next piece.
- **Nothing long is running:** a sparse check, about every 30 minutes, for an idle machine while work is waiting or an
  agent silent for half an hour. Act on it; otherwise stay silent. If the owner has started their own recurring check
  (`/loop` in Claude Code), leave this one off and let theirs do the job.
- **At every check:** read each active agent's own session or log, not its status line, and catch wasted or wrong steps
  (the wrong cases, a hand-written tool where one exists, a run that cannot show the result). Note how long each agent
  has spent against what it has shown, and each machine's disk and CPU use. Ask whether the target is moving against
  the baseline, and steer to it at once when it is not; an agent with no readings after ~30 minutes is asked for one.
- **Report** to the owner on milestones and decisions only, with the numbers that matter, in plain words.

To stop a run, kill its whole process tree (on a remote machine, the remote shell loop first) and check that no VM
outlives it. Wait on a process id or a completion notice, never on a `pgrep` pattern that matches its own command line.

## Finishing

When the goal is met or stopped: cancel your scheduled checks, stop every agent's runs, remove the worktrees and
scratch clones you created, leave the state file saying where things stand, and report the result and the branch.
