# session

A Yoke Plugin for the account's graphical session and the host's power actions: lock, unlock, log out,
suspend, hibernate, reboot (to the firmware's setup on demand), power off, and keep the host awake. It
speaks to systemd-logind; the session it speaks of is the one logind names as the account's display, since
the Plugin runs under the Core, in no session of its own.

| | |
| --- | --- |
| questions | `session.status` |
| streams | `session.status`: the same record, at every change |
| commands | `session.lock`, `session.unlock`, `session.logout`, `session.suspend`, `session.hibernate`, `session.hybrid-sleep`, `session.suspend-then-hibernate`, `session.reboot` `{firmware?}`, `session.poweroff`, `session.keep-awake.set` `{on, why?}`, `session.locker.set` `{locked}` |
| occurrences | `session.locked`, `session.unlocked`, `session.sleeping`, `session.woke`, `session.shutting-down` |
| needs | `display`: the locker it runs draws on the session's display |

Every payload is JSON and states `schema`.

## The status

A question and a stream of the same record, with a `sequence`: a client that subscribes and then asks holds
the present, and drops what the stream brings at or below the sequence it was answered with. It states the
`session` (`id`, `user`, `type`, `class`, `desktop`, `seat`, `tty`, `remote`, `active`, `locked_hint`,
`idle`, `idle_since`, `since`), whether it is `locked`, what logind lets the account do (`can`: by action,
`yes`, `challenge`, `no` or `na`), the `inhibitors` holding the host back (`what`, `who`, `why`, `mode`,
`uid`, `pid`), whether the Plugin keeps the host awake (`keep_awake`, `keep_awake_why`), its `locker`, and
whether the host is `preparing` to sleep or shut down, and, with a client locker, whether a lock is
`lock_wanted`. logind's changes are followed as it signals them:
at rest nothing is read on a clock.

## The commands

An action logind answers `no` (or `na`) for is refused before it is asked, as `permission_denied` (or
`unsupported`). `session.reboot` with `firmware: true` sets the next boot to the firmware's setup first.
`session.keep-awake.set` takes, or lets go of, an `idle` inhibitor in `block` mode, named after the Plugin
and `why`: an idle daemon that honours logind's inhibitors does not blank the screen nor lock it meanwhile.
It does not block sleep, so that a suspend asked by a person still happens.

## The locker

logind locks a session by telling whoever listens; where nobody does, `loginctl lock-session` and
`session.lock` change nothing on the screen. Given `--locker <program>` among the unit's arguments, the
Plugin is the one that listens: at every lock, from wherever it is asked, it runs the program, sets
logind's locked hint while it runs, and clears it when the program ends. logind's `Unlock` is passed on to
the program as SIGUSR1, as hyprlock and swaylock take it. The program is given the account's `HOME`, which
a unit's clean environment lacks, so that it finds its configuration. With `--lock-before-sleep` the
Plugin holds a `sleep` inhibitor in `delay` mode and, when the host is about to sleep, starts the locker
and lets go a moment later, so that the host wakes locked.

    args: ["--locker", "hyprlock", "--lock-before-sleep"]

With `--client-locker` instead, the locker is a client of the Plugin, a shell that draws the lock itself
(with `ext-session-lock`) and asks for the password. At logind's `Lock` the status says `lock_wanted: true`,
and the client locks; it says `session.locker.set` `{locked: true}` once its lock is up, which sets
logind's locked hint, and `{locked: false}` when a person unlocked it. logind's `Unlock` turns
`lock_wanted` back to false, for the client to let go. With `--lock-before-sleep` the host waits, before it
sleeps, up to 2.5 s for the client to say its lock is up. Without `--client-locker`, `session.locker.set` is
failed as `unsupported`.

    args: ["--client-locker", "--lock-before-sleep"]

Take it into an application with `yoke-compose add plugin https://github.com/yoke-project/yoke-plugin-session@<tag>`.
Build it with `yoke-compose build`, and try it from `try/`.

Licensed under the Apache License 2.0.
