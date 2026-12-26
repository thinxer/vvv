# Testing and development

Always run builds in a linked Git worktree for the task, including builds triggered by tests. Never build in the primary checkout. Reuse the task's worktree or create one under `.local/worktrees/`.

Keep testing and development dependencies inside this workspace. Do not install packages or tools on the host or elsewhere outside the workspace. Use Podman containers when a build or test requires additional tools.

Do not add a CPU data path unless the user explicitly confirms it.

The KDE test guest may be restarted as needed during development.

# Landing on main

When landing on `main`, prefer one atomic commit per logical change. Keep the supporting code, behavior, tests, and related documentation together. Avoid splitting a single change into commits by layer.

Separate commits make sense for changes that stand on their own, such as an independent refactor. Each commit should build and pass the relevant tests.
