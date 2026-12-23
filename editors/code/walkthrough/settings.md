# Choose a workspace mode

**Default** uses Bazel for repository mappings and external definitions. Pesto can fetch missing repositories and look up module metadata.

**Local Only** keeps file analysis and local navigation available without Bazel or registry requests. You can still start a task or debugger yourself.

**Restricted Mode** keeps highlighting available. The language server, Bazel tasks and debugger stay off.
