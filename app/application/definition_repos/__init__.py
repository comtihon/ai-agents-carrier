"""Definition repositories: git repositories of agents, workflows, pools and runners.

See docs/definition-repos.md. Modules:

* :mod:`.parser` — files of one commit → validated items (and problems);
* :mod:`.sync` — items → carrier's backends (create, update, prune);
* :mod:`.items` — edits of synced items: refused (read-only) or written back;
* :mod:`.service` — repository settings, secrets, webhooks, scheduling.
"""
