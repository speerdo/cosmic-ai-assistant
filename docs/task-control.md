# Stopping a task (CAA-12)

A **task** is what Cosmo does for one instruction: model round trips and tool
calls, or one local (reflex) command. This note says how a task can be cut
short, what Stop does in each state, what the conversation history keeps, and
when a held action is cancelled.

## Three ways a task is cut

| Cut | By | Ends a reasoning task | Ends a local or confirmed action |
| --- | --- | --- | --- |
| **Stopped** | `cosmo stop`, `Command::Stop`, or saying or typing "stop" / "cancel" | yes | yes |
| **Replaced** | a new instruction | yes | no |
| **Too long** | the task deadline | yes | yes |

A new instruction leaves a local or confirmed action alone because the user
asked for it directly and it is short: "next track" must not abort the "volume
up" just before it.

**Harmless commands** (player controls, volume, time and date) are not a new
instruction. They leave the running task and any held action alone. If one
fails locally and has to go to the model, it becomes a new instruction.

A **confirmation** is not a new instruction either, whether or not it
succeeds. A spoken one with no key held confirms nothing and cancels nothing.

## What Stop does

Stop is handled locally, with no model, before the paused check and without the
gate. It can only stop things: it never confirms, and it starts no action.

The phrase must be the whole utterance ("stop", "cancel", "stop that",
"cancel that", "cancel it", "stop everything", "cancel everything", "stop
talking", after filler such as "hey Cosmo" or "please"). "Stop the music" is a
player command.

| Daemon state | Stop |
| --- | --- |
| Idle, nothing held | Does nothing. A spoken Stop shows "Nothing to stop." on the overlay; `cosmo stop` and `cosmo say stop` print it. |
| Listening | Cancels the running task, holds and speech. A recording in progress continues. |
| Thinking | Drops the model request. |
| Acting | Drops the tool call. |
| Waiting | Cancels the held action. |
| Speaking | Cuts the speech off. |

It is the same while paused and while the screen is locked.

Once Stop returns, the stopped task starts no further tool call, and its late
text, speech, events and holds are dropped. It sends no `ToolFinished` or
`Usage`: clients take the action down on the `Idle` state, and the tokens still
show in `cosmo doctor`. The one event that may follow is `HoldResolved` for a
confirmed action that Stop cut off, which closes its card.

**What Stop cannot take back.** A call that was already running may still take
effect: a command sent to the terminal keeps running there, the desktop agent
may finish a request it has received, and text being typed finishes. That is
why such a call is recorded as "outcome unknown".

### Paused

Paused means the microphone is not used unless the user is holding the trigger
key. So while paused, `cosmo listen` and the wake word stay refused. A key hold
is recorded only when there is something to stop, and anything that isn't a
stop phrase is discarded without being shown or logged.

## Deadline

`task_deadline_secs` (default 180) limits one task. Time spent waiting for the
user doesn't count: a hold ends the task, and a confirmed action starts with a
fresh limit. When the limit is reached the task is cut like a Stop, and Cosmo
says what finished and what didn't.

## History after a cut

The history keeps:

1. the user's message;
2. every tool call that finished, with its result;
3. the call in flight, answered "INTERRUPTED: outcome unknown";
4. calls not yet started, answered "NOT RUN";
5. a closing assistant line saying why the task ended.

Every tool call therefore has a result, and the next user message follows an
assistant message, which every provider accepts.

A turn saves only what it added, so what a confirmed action records while the
turn runs is kept.

A task that is cut is not an AI failure: nothing is reported, and the provider
is still offered as the one to switch back to. The history is saved and the
result recorded before the next turn or a provider switch can start.

## What the daemon shows

When speech or a recording ends while a task is still in hand, the state goes
back to that task's (`Thinking` or `Acting`), so it can still be seen and
stopped. With no task in hand it is `Waiting` if an action is held, else
`Idle`.

## Held actions

A held action is cancelled by Stop, by a new instruction, by `cosmo cancel`,
or by expiry (120 s). Its history entry is rewritten from "HELD" to "NOT RUN".
A confirmed one reads "confirmed and running" until it ends, then says how it
ended. Its output is not added: that would send it to the provider, and doing
that is CAA-13's job.

## For CAA-13 (carrying on after a confirmation)

- A task is one value (`Task`): its cancel signals and its deadline. A held
  task can keep the time it has left and resume with it.
- Stop already cancels holds and confirmed actions, so a resumed task is
  stoppable without further work.
