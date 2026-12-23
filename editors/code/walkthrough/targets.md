# From label to definition

```text
//app:server
  └─┘ └────┘
 package  target
```

In **app/BUILD.bazel** you might find

```starlark
cc_binary(
    name = "server",
    srcs = ["main.cc"],
    deps = ["//lib:logging"],
)
```

Try searching for **server**, **//app** or **cc_binary**. Each result names the workspace folder it belongs to.
