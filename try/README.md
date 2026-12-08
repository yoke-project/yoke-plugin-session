# Trying session

This directory is an application project that uses the Plugin in `..`: `yoke-compose init` made it and
`add plugin .. --yes` took the Plugin into it. Nothing here is the Plugin, and taking the Plugin into
another application never takes this directory.

| Path | What it is |
| --- | --- |
| `yoke.yaml` | the application: the unit `session` and the channel `panel`, a local socket for one client |
| `ui/` | the panel: an interface client written with Slint and the Rust interface library. It shows the session, what logind allows and what holds the host back, and has a button for every command. It reaches the Plugin through the contract alone and links none of its code |
| `follow/` | an interface client: it asks every question, follows every stream and every event of the unit, and prints each as one line |
| `run.sh` | runs the application on a local Core, grants what the Plugin declares, and opens the panel, or follows the unit with `--follow` |

```sh
./run.sh                        # the panel; closing it stops everything
./run.sh --follow --seconds 10  # one line per answer, frame and event, in place of the panel
```

The panel's buttons do what they say: Suspend suspends this host, Power off powers it off. With the panel
open, lock the session from a terminal with `loginctl lock-session`: the Plugin runs no locker in `try/`
(none is named), and the panel shows logind's hint change. A command goes from another terminal, as
`run.sh` says:

    echo '{"on":true}' | YOKE_INSTANCE=<instance> yoke unit command session session.keep-awake.set --input -
