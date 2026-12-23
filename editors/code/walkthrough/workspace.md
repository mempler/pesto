# A Bazel workspace

```text
project/
├── MODULE.bazel
├── app/
│   ├── BUILD.bazel
│   └── main.cc
└── lib/
    ├── BUILD.bazel
    └── logging.cc
```

Open **project** to see both packages. Add another project with **File → Add Folder to Workspace**.

If you open just **app**, Pesto looks up the parent Bazel root. Labels still start there.
