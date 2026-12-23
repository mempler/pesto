use std::fmt::Write;

use expect_test::Expect;
use expect_test::expect;
use pesto_hir::Db;

use crate::Analysis;
use crate::CompletionItemKind;
use crate::FilePosition;
use crate::completions::CompletionRelevance;

fn check_completions(fixture: &str, expect: Expect) {
    check_completions_with_options(fixture, false, expect);
}

fn check_completions_with_options(
    fixture: &str,
    include_builtins_and_keywords: bool,
    expect: Expect,
) {
    let (mut analysis, fixture) = Analysis::from_single_file_fixture(fixture);
    analysis.db.set_all_workspace_targets(
        [
            "//:foo",
            "//:bar",
            "//bar:bar",
            "//foo:foo",
            "//foo/bar:bar",
            "//foo/bar:baz",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );

    let completions = analysis
        .snapshot()
        .completions(
            fixture
                .cursor_pos
                .map(|(file_id, pos)| FilePosition { file_id, pos })
                .unwrap(),
            Some(String::new()),
            false,
        )
        .unwrap()
        .unwrap();

    let mut completions = completions
        .into_iter()
        .filter(|item| {
            include_builtins_and_keywords
                || (item.relevance != CompletionRelevance::Builtin
                    && item.kind != CompletionItemKind::Keyword)
        })
        .collect::<Vec<_>>();
    completions.sort_by(|item1, item2| item1.label.cmp(&item2.label));

    let expected = completions
        .into_iter()
        .fold(String::new(), |mut acc, item| {
            writeln!(acc, "{item:?}").unwrap();
            acc
        });

    expect.assert_eq(&expected);
}

#[test]
fn test_empty() {
    check_completions_with_options(
        r#"
$0
"#,
        true,
        expect![[r#"
                CompletionItem { label: "False", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "None", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "True", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "abs", kind: Function, mode: None, filter_text: None, detail: Some("def abs(x0: Any) -> Any"), documentation: Some("`abs(x)` takes either an integer or a float, and returns the absolute value of that number (a non-negative number with the same magnitude).  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "all", kind: Function, mode: None, filter_text: None, detail: Some("def all(x0: Any) -> bool"), documentation: Some("`all(x)` returns `False` if any element of the iterable sequence x is false. If the iterable is empty, it returns `True`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "any", kind: Function, mode: None, filter_text: None, detail: Some("def any(x0: Any) -> bool"), documentation: Some("`any(x)` returns `True` if any element of the iterable sequence x is true. If the iterable is empty, it returns `False`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "attr", kind: Module, mode: None, filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: Builtin }
                CompletionItem { label: "bool", kind: Function, mode: None, filter_text: None, detail: Some("def bool(x0: Any = None) -> bool"), documentation: Some("`bool(x)` interprets `x` as a Boolean value---`True` or `False`. With no argument, `bool()` returns `False`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "bytes", kind: Function, mode: None, filter_text: None, detail: Some("def bytes(x0: Any) -> bytes"), documentation: Some("`bytes(x)` converts its argument to a `bytes`.  \n  \nIf x is a `bytes`, the result is `x`.  \n&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a string, the result is a `bytes` whose elements are the UTF-8 encoding of the string. Each element of the string that is not part of a valid encoding of a code point is replaced by the UTF-8 encoding of the replacement character, U+FFFD.  \n&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is an iterable sequence of int values, the result is a `bytes` whose elements are those integers. It is an error if any element is not in the range 0-255.  \n  \n```python  \nbytes(\"hello 😃\")\t\t# b\"hello 😃\"  \nbytes(b\"hello 😃\")\t\t# b\"hello 😃\"  \nbytes(\"hello 😃\"[:-1])          # b\"hello ���\"  \nbytes([65, 66, 67])\t\t# b\"ABC\"  \nbytes(65)\t\t\t# error: got int, want string, bytes, or iterable of int  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "def", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "dict", kind: Function, mode: None, filter_text: None, detail: Some("def dict(x0: dict[Unknown, Unknown] | Iterable[Iterable[Any]] = None, **kwargs) -> dict[Unknown, Unknown]"), documentation: Some("`dict` creates a dictionary.  It accepts up to one positional  \nargument, which is interpreted as an iterable of two-element  \nsequences (pairs), each specifying a key/value pair in  \nthe resulting dictionary.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n`dict` also accepts any number of keyword arguments, each of which  \nspecifies a key/value pair in the resulting dictionary;  \neach keyword is treated as a string.  \n  \n```python  \ndict()                          # {}, empty dictionary  \ndict([(1, 2), (3, 4)])          # {1: 2, 3: 4}  \ndict([(1, 2), [\"a\", \"b\"]])      # {1: 2, \"a\": \"b\"}  \ndict(one=1, two=2)              # {\"one\": 1, \"two\", 1}  \ndict([(1, 2)], x=3)             # {1: 2, \"x\": 3}  \n```  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nWith no arguments, `dict()` returns a new empty dictionary.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n`dict(x)` where x is a dictionary returns a new copy of x.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "dir", kind: Function, mode: None, filter_text: None, detail: Some("def dir(x0: Any) -> list[string]"), documentation: Some("`dir(x)` returns a new sorted list of the names of the attributes (fields and methods) of its operand.  \nThe attributes of a value `x` are the names `f` such that `x.f` is a valid expression.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nFor example,  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \ndir(\"hello\")                    # ['capitalize', 'count', ...], the methods of a string  \n```  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nSeveral types known to the interpreter, such as list, string, and dict, have methods, but none have fields.  \nHowever, an application may define types with fields that may be read or set by statements such as these:  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```text  \ny = x.f  \nx.f = y  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "enumerate", kind: Function, mode: None, filter_text: None, detail: Some("def enumerate(x0: Any) -> list[tuple[int, Any]]"), documentation: Some("`enumerate(x)` returns a list of (index, value) pairs, each containing  \nsuccessive values of the iterable sequence xand the index of the value  \nwithin the sequence.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe optional second parameter, `start`, specifies an integer value to  \nadd to each index.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nenumerate([\"zero\", \"one\", \"two\"])               # [(0, \"zero\"), (1, \"one\"), (2, \"two\")]  \nenumerate([\"one\", \"two\"], 1)                    # [(1, \"one\"), (2, \"two\")]  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "fail", kind: Function, mode: None, filter_text: None, detail: Some("def fail(msg: string = None, attr: string = None, sep: Literal[\" \"] = None, *args: Any) -> Never"), documentation: Some("The `fail(*args)` function causes execution to fail  \nwith an error message that includes the string forms of the argument values.  \nThe precise formatting depends on the implementation.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nfail(\"oops\")\t\t\t# \"fail: oops\"  \nfail(\"oops\", 1, False)\t\t# \"fail: oops 1 False\"  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "float", kind: Function, mode: None, filter_text: None, detail: Some("def float(x0: Any) -> float"), documentation: Some("`float(x)` interprets its argument as a floating-point number.  \n  \nIf x is a `float`, the result is x.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is an `int`, the result is the floating-point value nearest x.  \nThe call fails if x is too large to represent as a finite `float`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a `bool`, the result is `1.0` for `True` and `0.0` for `False`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a string, the string is interpreted as a floating-point literal.  \nThe function also recognizes the names `Inf` (or `Infinity`) and `NaN`,  \noptionally preceded by a `+` or `-` sign.  \nThese construct the IEEE 754 non-finite values.  \nLetter case is not significant.  \nThe call fails if the literal denotes a value too large to represent as  \na finite `float`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nWith no argument, `float()` returns `0.0`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "for", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "getattr", kind: Function, mode: None, filter_text: None, detail: Some("def getattr(x0: Any, x1: string, x2: Any = None) -> Any"), documentation: Some("`getattr(x, name[, default])` returns the value of the attribute (field or method) of x named `name`  \nif it exists. If not, it either returns `default` (if specified) or raises an error.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n`getattr(x, \"f\")` is equivalent to `x.f`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \ngetattr(\"banana\", \"split\")(\"a\")\t       \t\t# [\"b\", \"n\", \"n\", \"\"], equivalent to \"banana\".split(\"a\")  \ngetattr(\"banana\", \"myattr\", \"mydefault\")\t# \"mydefault\"  \n```  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe three-argument form `getattr(x, name, default)` returns the  \nprovided `default` value instead of failing.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "hasattr", kind: Function, mode: None, filter_text: None, detail: Some("def hasattr(x0: Any, x1: string) -> bool"), documentation: Some("`hasattr(x, name)` reports whether x has an attribute (field or method) named `name`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "hash", kind: Function, mode: None, filter_text: None, detail: Some("def hash(x0: Any) -> int"), documentation: Some("`hash(x)` returns an integer hash of a string or bytes x  \nsuch that two equal values have the same hash.  \nIn other words `x == y` implies `hash(x) == hash(y)`.  \nAny other type of argument in an error, even if it is suitable as the key of a dict.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIn the interests of reproducibility of Starlark program behavior over time and  \nacross implementations, the specific hash function for bytes is 32-bit FNV-1a,  \nand the hash function for strings is the same as that implemented by  \n[java.lang.String.hashCode](https://docs.oracle.com/javase/7/docs/api/java/lang/String.html#hashCode),  \na simple polynomial accumulator over the UTF-16 transcoding of the string:  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \ns[0]*31^(n-1) + s[1]*31^(n-2) + ... + s[n-1]  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "if", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "int", kind: Function, mode: None, filter_text: None, detail: Some("def int(x0: Any, x1: int = None) -> int"), documentation: Some("`int(x[, base])` interprets its argument as an integer.  \n  \nIf `x` is an `int`, the result is `x`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a `float`, the result is the integer value nearest to x,  \ntruncating towards zero. It is an error if x is not finite (`NaN`  \nor infinity).  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a `bool`, the result is 0 for `False` or 1 for `True`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a string, it is interpreted as a sequence of digits in the  \nspecified base, decimal by default.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf `base` is zero, x is interpreted like an integer literal,  \nthe base being inferred from an optional base prefix such as  \n`0b`, `0o`, or `0x` preceding the first digit.  \n  \nWhen a nonzero `base` is provided explicitly,  \nits value must be between 2 and 36.  \nThe letters `a-z` represent the digits 11 through 35.  \nA matching base prefix is also permitted, and has no effect.  \n  \nIrrespective of base, the string may start with an optional `+` or `-`,  \nindicating the sign of the result.  \n  \n```python  \nint(\"21\")          # 21  \nint(\"1234\", 16)    # 4660  \nint(\"0x1234\", 16)  # 4660  \nint(\"0x1234\", 0)   # 4660  \nint(\"0b0\", 16)     # 176  \nint(\"0b111\", 0)    # 7  \nint(\"0x1234\")      # error (invalid base 10 number)  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "lambda", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "len", kind: Function, mode: None, filter_text: None, detail: Some("def len(x0: Any) -> int"), documentation: Some("`len(x)` returns the number of elements in its argument.  \n  \nIt is a dynamic error if its argument is not a sequence.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "licenses", kind: Function, mode: None, filter_text: None, detail: Some("def licenses(license_types: list[string]) -> None"), documentation: Some("`licenses()` specifies the default license type (or types) of the build rules in a `BUILD` file. The `licenses()` directive should appear close to the beginning of the `BUILD` file, before any build rules, as it sets the `BUILD`-file scope default for build rule license types.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "list", kind: Function, mode: None, filter_text: None, detail: Some("def list(x0: Any = None) -> list[Any]"), documentation: Some("`list` constructs a list.  \n  \n`list(x)` returns a new list containing the elements of the iterable sequence x.  \n&nbsp;&nbsp;&nbsp;&nbsp;  \nWith no argument, `list()` returns a new empty list.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "load", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "max", kind: Function, mode: None, filter_text: None, detail: Some("def max(*args: Any, key: Any = None) -> Any"), documentation: Some("`max(x)` returns the greatest element in the iterable sequence x.  \n  \nIt is an error if any element does not support ordered comparison,  \nor if the sequence is empty.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe optional named parameter `key` specifies a function to be applied  \nto each element prior to comparison.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nmax([3, 1, 4, 1, 5, 9])                         # 9  \nmax(\"two\", \"three\", \"four\")                     # \"two\", the lexicographically greatest  \nmax(\"two\", \"three\", \"four\", key=len)            # \"three\", the longest  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "min", kind: Function, mode: None, filter_text: None, detail: Some("def min(*args: Any, key: Any = None) -> Any"), documentation: Some("`min(x)` returns the least element in the iterable sequence x.  \n  \nIt is an error if any element does not support ordered comparison,  \nor if the sequence is empty.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe optional named parameter `key` specifies a function to be applied  \nto each element prior to comparison.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nmin([3, 1, 4, 1, 5, 9])                         # 1  \nmin(\"two\", \"three\", \"four\")                     # \"four\", the lexicographically least  \nmin(\"two\", \"three\", \"four\", key=len)            # \"two\", the shortest  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "module_extension", kind: Function, mode: None, filter_text: None, detail: Some("def module_extension(implementation: Unknown, tag_classes: Unknown = {}, doc: string | None = None, environ: Sequence[string] = [], os_dependent: bool = False, arch_dependent: bool = False) -> Unknown"), documentation: Some("Creates a new module extension. Store it in a global value, so that it can be exported and used in a MODULE.bazel file with `use_extension`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "package", kind: Function, mode: None, filter_text: None, detail: Some("def package(default_applicable_licenses: list[Label] = [], default_visibility: list[Label] = [], default_deprecation: string = \"\", default_package_metadata: list[Label], default_testonly: bool = False, features: list[string] = []) -> None"), documentation: Some("This function declares metadata that applies to every rule in the package. It is used at most once within a package (BUILD file).  \n  \nFor the counterpart that declares metadata applying to every rule in the whole repository, use the `repo()` function in the `REPO.bazel` file at the root of your repo. The `repo()` function takes exactly the same arguments as `package()`.  \n  \nThe package() function should be called right after all the load() statements at the top of the file, before any rule.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "pass", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "print", kind: Function, mode: None, filter_text: None, detail: Some("def print(*args: Any, sep: string = None) -> None"), documentation: Some("`print(*args, sep=\" \")` prints its arguments, followed by a newline.  \nArguments are formatted as if by `str(x)` and separated with a space,  \nunless an alternative separator is specified by a `sep` named argument.  \n  \nExample:  \n  \n```python  \nprint(1, \"hi\", x=3)                             # \"1 hi x=3\\n\"  \nprint(\"hello\", \"world\")                         # \"hello world\\n\"  \nprint(\"hello\", \"world\", sep=\", \")               # \"hello, world\\n\"  \n```  \n  \nTypically the formatted string is printed to the standard error file,  \nbut the exact behavior is a property of the Starlark thread and is  \ndetermined by the host application.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "provider", kind: Function, mode: None, filter_text: None, detail: Some("def provider(*args, **kwargs) -> Unknown"), documentation: Some("See the [Bazel Build Encyclopedia](https://bazel.build/reference/be/overview) for more details.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "range", kind: Function, mode: None, filter_text: None, detail: Some("def range(x0: int, x1: int = None, x2: int = None) -> range"), documentation: Some("`range` returns an immutable sequence of integers defined by the specified interval and stride.  \n  \n```python  \nrange(stop)                             # equivalent to range(0, stop)  \nrange(start, stop)                      # equivalent to range(start, stop, 1)  \nrange(start, stop, step)  \n```  \n  \n`range` requires between one and three integer arguments.  \nWith one argument, `range(stop)` returns the ascending sequence of non-negative integers less than `stop`.  \nWith two arguments, `range(start, stop)` returns only integers not less than `start`.  \n  \nWith three arguments, `range(start, stop, step)` returns integers  \nformed by successively adding `step` to `start` until the value meets or passes `stop`.  \nA call to `range` fails if the value of `step` is zero.  \n  \nA call to `range` does not materialize the entire sequence, but  \nreturns a fixed-size value of type `\"range\"` that represents the  \nparameters that define the sequence.  \nThe `range` value is iterable and may be indexed efficiently.  \n  \n```python  \nlist(range(10))                         # [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]  \nlist(range(3, 10))                      # [3, 4, 5, 6, 7, 8, 9]  \nlist(range(3, 10, 2))                   # [3, 5, 7, 9]  \nlist(range(10, 3, -2))                  # [10, 8, 6, 4]  \n```  \n  \nThe `len` function applied to a `range` value returns its length.  \nThe truth value of a `range` value is `True` if its length is non-zero.  \n  \nRange values are comparable: two `range` values compare equal if they  \ndenote the same sequence of integers, even if they were created using  \ndifferent parameters.  \n  \nRange values are not hashable.  <!-- should they be? -->  \n  \nThe `str` function applied to a `range` value yields a string of the  \nform `range(10)`, `range(1, 10)`, or `range(1, 10, 2)`.  \n  \nThe `x in y` operator, where `y` is a range, reports whether `x` is equal to  \nsome member of the sequence `y`; the operation fails unless `x` is a  \nnumber.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "repository_rule", kind: Function, mode: None, filter_text: None, detail: Some("def repository_rule(implementation: Unknown, attrs: dict[string, Unknown] | None = None, local: bool = None, environ: Sequence[string] = [], configure: bool = False, remotable: bool = False, doc: string | None = None) -> callable"), documentation: Some("Creates a new repository rule. Store it in a global value, so that it can be loaded and called from a `module extension` implementation function, or used by `use_repo_rule`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "repr", kind: Function, mode: None, filter_text: None, detail: Some("def repr(x0: Any) -> string"), documentation: Some("`repr(x)` formats its argument as a string.  \n  \nAll strings in the result are double-quoted.  \n  \n```python  \nrepr(1)                 # '1'  \nrepr(\"x\")               # '\"x\"'  \nrepr([1, \"x\"])          # '[1, \"x\"]'  \n```  \n  \nWhen applied to a string containing valid text,  \n`repr` returns a string literal that denotes that string.  \nWhen applied to a string containing an invalid UTF-K sequence,  \n`repr` uses `\\x` and `\\u` escapes with out-of-range values to indicate  \nthe invalid elements; the result is not a valid literal.  \n  \n```python  \nrepr(\"🙂\"[:1])\t\t# \"\\xf0\" (UTF-8) or \"\\ud83d\" (UTF-16)  \n\"\\xf0\"                  # error: non-ASCII hex escape  \n\"\\ud83d\"                # error: invalid Unicode code point U+D83D  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "reversed", kind: Function, mode: None, filter_text: None, detail: Some("def reversed(x0: Any) -> list[Any]"), documentation: Some("`reversed(x)` returns a new list containing the elements of the iterable sequence x in reverse order.  \n  \n```python  \nreversed(range(5))                              # [4, 3, 2, 1, 0]  \nreversed({\"one\": 1, \"two\": 2}.keys())           # [\"two\", \"one\"]  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "rule", kind: Function, mode: None, filter_text: None, detail: Some("def rule(*args, **kwargs) -> Unknown"), documentation: Some("See the [Bazel Build Encyclopedia](https://bazel.build/reference/be/overview) for more details.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "sorted", kind: Function, mode: None, filter_text: None, detail: Some("def sorted(x0: Any, reverse: bool = None, key: Any = None) -> list[Any]"), documentation: Some("`sorted(x)` returns a new list containing the elements of the iterable sequence x,  \nin sorted order.  The sort algorithm is stable.  \n  \nThe optional named boolean parameter `reverse`, if true, causes `sorted` to  \nreturn results in reverse sorted order.  \n  \nThe optional named parameter `key` specifies a function of one  \nargument to apply to obtain the value's sort key.  \nThe default behavior is the identity function.  \nThe `key` function is called exactly once per element of the sequence, in order,  \neven for a single-element list.  \n  \n```python  \nsorted([3, 1, 4, 1, 5, 9])                                 # [1, 1, 3, 4, 5, 9]  \nsorted([3, 1, 4, 1, 5, 9], reverse=True)                   # [9, 5, 4, 3, 1, 1]  \n  \nsorted([\"two\", \"three\", \"four\"], key=len)                  # [\"two\", \"four\", \"three\"], shortest to longest  \nsorted([\"two\", \"three\", \"four\"], key=len, reverse=True)    # [\"three\", \"four\", \"two\"], longest to shortest  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "str", kind: Function, mode: None, filter_text: None, detail: Some("def str(x0: Any) -> string"), documentation: Some("`str(x)` formats its argument as a string.  \n  \nIf x is a string, the result is x (without quotation).  \nAll other strings, such as elements of a list of strings, are double-quoted.  \n  \n```python  \nstr(1)                          # '1'  \nstr(\"x\")                        # 'x'  \nstr([1, \"x\"])                   # '[1, \"x\"]'  \nstr(0.0)                        # '0.0'        (formatted as if by \"%g\")  \nstr(b\"abc\")                     # 'abc'  \n```  \n  \nThe string form of a bytes value is the UTF-K decoding of the bytes.  \nEach byte that is not part of a valid encoding is replaced by the  \nUTF-K encoding of the replacement character, U+FFFD.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "struct", kind: Function, mode: None, filter_text: None, detail: Some("def struct(*args, **kwargs) -> Unknown"), documentation: Some("See the [Bazel Build Encyclopedia](https://bazel.build/reference/be/overview) for more details.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "tag_class", kind: Function, mode: None, filter_text: None, detail: Some("def tag_class(attrs: dict[string, Unknown] = {}, doc: string | None = None) -> tag_class"), documentation: Some("Creates a new `tag_class` object, which defines an attribute schema for a class of tags, which are data objects usable by a module extension.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "tuple", kind: Function, mode: None, filter_text: None, detail: Some("def tuple(x0: Any = None) -> Any"), documentation: Some("`tuple(x)` returns a tuple containing the elements of the iterable x.  \n  \nWith no arguments, `tuple()` returns the empty tuple.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "type", kind: Function, mode: None, filter_text: None, detail: Some("def type(x0: Any) -> string"), documentation: Some("`type(x)` returns a string describing the type of its operand.  \n  \n```python  \ntype(None)              # \"NoneType\"  \ntype(0)                 # \"int\"  \ntype(0.0)               # \"float\"  \n&nbsp;&nbsp;&nbsp;&nbsp;```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "zip", kind: Function, mode: None, filter_text: None, detail: Some("def zip(*args: Any) -> list[Any]"), documentation: Some("`zip()` returns a new list of n-tuples formed from corresponding  \nelements of each of the n iterable sequences provided as arguments to  \n`zip`.  That is, the first tuple contains the first element of each of  \nthe sequences, the second element contains the second element of each  \nof the sequences, and so on.  The result list is only as long as the  \nshortest of the input sequences.  \n  \n```python  \nzip()                                   # []  \nzip(range(5))                           # [(0,), (1,), (2,), (3,), (4,)]  \nzip(range(10), [\"a\", \"b\", \"c\"])         # [(0, \"a\"), (1, \"b\"), (2, \"c\")]  \n```  "), is_snippet: false, relevance: Builtin }
            "#]],
    );
}

#[test]
fn test_parameters() {
    check_completions(
        r#"
abc = 1
def foo(x, y):
    pass
    x + $0
"#,
        expect![[r#"
                CompletionItem { label: "abc", kind: Variable, mode: None, filter_text: None, detail: Some("Literal[1]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Function, mode: None, filter_text: None, detail: Some("def foo(x, y) -> None"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "x", kind: Variable, mode: None, filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "y", kind: Variable, mode: None, filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_arguments() {
    check_completions(
        r#"
def foo(x, y):
    pass

foo(
    $0
)
"#,
        expect![[r#"
                CompletionItem { label: "foo", kind: Function, mode: None, filter_text: None, detail: Some("def foo(x, y) -> None"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "x=", kind: Variable, mode: Some(InsertText("x = ")), filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: Parameter }
                CompletionItem { label: "y=", kind: Variable, mode: Some(InsertText("y = ")), filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: Parameter }
            "#]],
    );
}

#[test]
fn test_variables() {
    check_completions(
        r#"
x = 1
y = 2
$0
"#,
        expect![[r#"
                CompletionItem { label: "x", kind: Variable, mode: None, filter_text: None, detail: Some("Literal[1]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "y", kind: Variable, mode: None, filter_text: None, detail: Some("Literal[2]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_fields() {
    check_completions(
        r#"
foo = struct(x = 1, y = 2)
foo.$0
"#,
        expect![[r#"
                CompletionItem { label: "x", kind: Field, mode: None, filter_text: None, detail: Some("Literal[1]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "y", kind: Field, mode: None, filter_text: None, detail: Some("Literal[2]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_dict_keys() {
    check_completions(
        r#"
d = {"a": 1, "b": 2}
d["$0"]
"#,
        expect![[r#"
                CompletionItem { label: "a", kind: Constant, mode: None, filter_text: None, detail: Some("int"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "b", kind: Constant, mode: None, filter_text: None, detail: Some("int"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_label_completions_1() {
    check_completions(
        r#"
label = "//$0"
"#,
        expect![[r#"
                CompletionItem { label: "bar", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_label_completions_2() {
    check_completions(
        r#"
label = "//fo$0"
"#,
        expect![[r#"
                CompletionItem { label: "bar", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_label_completions_3() {
    check_completions(
        r#"
label = "//:$0"
"#,
        expect![[r#"
                CompletionItem { label: "bar", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_label_completions_4() {
    check_completions(
        r#"
label = "//:f$0"
"#,
        expect![[r#"
                CompletionItem { label: "bar", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_label_completions_5() {
    check_completions(
        r#"
label = "//foo:$0"
"#,
        expect![[r#"
                CompletionItem { label: "foo", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_label_completions_6() {
    check_completions(
        r#"
label = "//foo/$0"
"#,
        expect![[r#"
                CompletionItem { label: "bar", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

#[test]
fn test_label_completions_7() {
    check_completions(
        r#"
label = "//foo/bar:b$0"
"#,
        expect![[r#"
                CompletionItem { label: "bar", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "baz", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
    );
}

fn load_symbols(source: &str) -> Vec<super::CompletionItem> {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = crate::Fixture::new(&mut analysis.db);
    fixture.add_file(
        &mut analysis.db,
        "//:defs.bzl",
        r#"FIRST = 1
SECOND = 2
_private = 3

def compile_tool(name):
    """Compile the selected tool."""
    return name
"#,
    );
    fixture.add_file(&mut analysis.db, "//:main.bzl", source);
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let (file_id, pos) = fixture.cursor_pos.unwrap();
    analysis
        .snapshot()
        .completions(FilePosition { file_id, pos }, None, false)
        .unwrap()
        .unwrap()
}

#[test]
fn load_symbols_skip_other_direct_and_aliased_imports_and_keep_docs() {
    let empty = load_symbols("load('//:defs.bzl', 'FIRST', '$0', local='SECOND')");
    assert_eq!(empty.len(), 1, "{empty:?}");
    assert_eq!(empty[0].label, "compile_tool");
    let source = "load('//:defs.bzl', 'FIRST', 'comp$0_stale', local='SECOND')";
    let items = load_symbols(source);
    assert_eq!(items.len(), 1, "{items:?}");
    let item = &items[0];
    assert_eq!(item.label, "compile_tool");
    assert_eq!(item.kind, CompletionItemKind::Function);
    assert!(
        item.detail
            .as_deref()
            .unwrap()
            .contains("compile_tool(name")
    );
    assert_eq!(
        item.documentation.as_deref().map(str::trim_end),
        Some("Compile the selected tool.")
    );
    let Some(super::CompletionMode::TextEdit(super::Edit::TextEdit(edit))) = &item.mode else {
        panic!("expected a symbol replacement: {item:?}");
    };
    let mut result = source.replace("$0", "");
    result.replace_range(std::ops::Range::<usize>::from(edit.range), &edit.new_text);
    assert_eq!(
        result,
        "load('//:defs.bzl', 'FIRST', 'compile_tool', local='SECOND')"
    );
}

#[test]
fn load_symbols_replace_only_the_remote_name_and_keep_the_current_item() {
    for value in ["SE$0COND", "SE$0_old"] {
        let source = format!("load('//:defs.bzl', local=r'{value}')");
        let items = load_symbols(&source);
        assert!(!items.iter().any(|item| item.label == "_private"));
        let item = items.iter().find(|item| item.label == "SECOND").unwrap();
        assert_eq!(item.kind, CompletionItemKind::Variable);
        assert!(item.detail.is_some());
        let Some(super::CompletionMode::TextEdit(super::Edit::TextEdit(edit))) = &item.mode else {
            panic!("expected a symbol replacement: {item:?}");
        };
        let mut result = source.replace("$0", "");
        result.replace_range(std::ops::Range::<usize>::from(edit.range), &edit.new_text);
        assert_eq!(result, "load('//:defs.bzl', local=r'SECOND')");
    }
}

#[test]
fn test_indexed_label_completions() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
    fixture.add_file_with_options(
        &mut analysis.db,
        "//pkg:BUILD.bazel",
        "rust_library(name = \"indexed_lib\")\n",
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Build,
            is_external: false,
        },
    );
    fixture.add_file_with_options(
        &mut analysis.db,
        "//app:BUILD.bazel",
        "rust_binary(name = \"app\", deps = [\"//pkg:$0\"])\n",
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Build,
            is_external: false,
        },
    );
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let pos = fixture
        .cursor_pos
        .map(|(file_id, pos)| FilePosition { file_id, pos })
        .unwrap();
    let items = analysis
        .snapshot()
        .completions(pos, Some(":".to_string()), false)
        .unwrap()
        .unwrap();
    assert!(items.iter().any(|i| i.label == "indexed_lib"));
}

fn build_label_items(source: &str, trigger: Option<&str>) -> Vec<super::CompletionItem> {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
    for (path, text) in [
        ("//app:BUILD.bazel", source),
        (
            "//dev-tools/core-lib:BUILD.bazel",
            "# Public API for tooling.\nrust_library(name = 'api-v1.2')\nfilegroup(name = 'other')\n",
        ),
        (
            "@other//dev-tools/core-lib:BUILD.bazel",
            "filegroup(name = 'api-v1.9')\n",
        ),
    ] {
        fixture.add_file_with_options(
            &mut analysis.db,
            path,
            text,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
    }
    loader.add_files_from_fixture(&analysis.db, &fixture);
    analysis.db.set_all_workspace_targets(
        [
            "//dev-tools/core-lib:api-v1.2",
            "//dev-tools/core-lib:generated/artifact-v2.bin",
            "//dev-tools/tests:tests",
            "//:root-tool",
            "//app-extra:local-other",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    let (file_id, pos) = fixture.cursor_pos.unwrap();
    analysis
        .snapshot()
        .completions(
            FilePosition { file_id, pos },
            trigger.map(String::from),
            false,
        )
        .unwrap()
        .unwrap_or_default()
}

fn check_label_edit(
    source: &str,
    trigger: &str,
    label: &str,
    expected: &str,
) -> super::CompletionItem {
    let items = build_label_items(source, Some(trigger));
    assert_eq!(items.len(), 1, "{items:?}");
    let item = items.into_iter().next().unwrap();
    assert_eq!(item.label, label);
    let Some(super::CompletionMode::TextEdit(super::Edit::TextEdit(edit))) = &item.mode else {
        panic!("expected an explicit replacement: {item:?}");
    };
    let mut result = source.replace("$0", "");
    result.replace_range(std::ops::Range::<usize>::from(edit.range), &edit.new_text);
    assert_eq!(result, expected);
    item
}

#[test]
fn build_label_replaces_dotted_target_and_shows_indexed_docs() {
    let item = check_label_edit(
        "cc_library(name='café', deps=[r'//dev-tools/core-lib:api-v1.$0old'])",
        ".",
        "api-v1.2",
        "cc_library(name='café', deps=[r'//dev-tools/core-lib:api-v1.2'])",
    );
    assert_eq!(
        item.detail.as_deref(),
        Some("rust_library //dev-tools/core-lib:api-v1.2")
    );
    assert_eq!(
        item.documentation.as_deref(),
        Some("Public API for tooling.")
    );
}

#[test]
fn build_label_hyphen_trigger_stays_in_current_package() {
    let item = check_label_edit(
        "filegroup(name='local-lib')\nfilegroup(name='user', srcs=[':local-$0stale'])",
        "-",
        "local-lib",
        "filegroup(name='local-lib')\nfilegroup(name='user', srcs=[':local-lib'])",
    );
    assert_eq!(item.detail.as_deref(), Some("filegroup //app:local-lib"));
}

#[test]
fn build_label_completes_package_segment_before_existing_suffix() {
    let item = check_label_edit(
        "cc_library(name='user', deps=['//dev-tools/co$0-old:api-v1.2'])",
        "",
        "core-lib",
        "cc_library(name='user', deps=['//dev-tools/core-lib:api-v1.2'])",
    );
    assert_eq!(item.kind, CompletionItemKind::Folder);
    check_label_edit(
        "cc_library(name='user', deps=['//dev-$0old/core-lib:api-v1.2'])",
        "-",
        "dev-tools",
        "cc_library(name='user', deps=['//dev-tools/core-lib:api-v1.2'])",
    );
}

#[test]
fn build_label_keeps_query_only_targets_and_directory_prefixes() {
    let item = check_label_edit(
        "filegroup(name='user', srcs=['//dev-tools/core-lib:generated/art$0.old'])",
        "",
        "artifact-v2.bin",
        "filegroup(name='user', srcs=['//dev-tools/core-lib:generated/artifact-v2.bin'])",
    );
    assert_eq!(
        item.detail.as_deref(),
        Some("//dev-tools/core-lib:generated/artifact-v2.bin")
    );
    check_label_edit(
        "filegroup(name='user', srcs=['//:$0old'])",
        ":",
        "root-tool",
        "filegroup(name='user', srcs=['//:root-tool'])",
    );
}

#[test]
fn build_label_keeps_fuzzy_matches_after_prefix_matches() {
    let items = build_label_items(
        "filegroup(name='app-lib')\nfilegroup(name='lib_api')\nfilegroup(name='user', srcs=[':lib$0'])",
        None,
    );
    assert_eq!(items.len(), 2, "{items:?}");
    let exact = items.iter().find(|i| i.label == "lib_api").unwrap();
    let fuzzy = items.iter().find(|i| i.label == "app-lib").unwrap();
    assert!(exact.sort_text() < fuzzy.sort_text());
    check_label_edit(
        "filegroup(name='lib_api')\nfilegroup(name='user', srcs=[':la$0'])",
        "",
        "lib_api",
        "filegroup(name='lib_api')\nfilegroup(name='user', srcs=[':lib_api'])",
    );
}

#[test]
fn build_label_skips_unrelated_build_strings() {
    for source in [
        "filegroup(name='//dev-tools/core-lib:$0')",
        "filegroup(name='user', tags=['//dev-tools/core-lib:$0'])",
        "genrule(name='user', cmd='//dev-tools/core-lib:$0')",
    ] {
        assert!(build_label_items(source, None).is_empty(), "{source}");
    }
}

#[test]
fn test_rule_snippet_completion() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
    fixture.add_file(
        &mut analysis.db,
        "main.bzl",
        r#"
def _impl(ctx):
    pass

my_rule = rule(
    implementation = _impl,
    attrs = {
        "src": attr.string(mandatory = True),
    },
)

my_r$0
"#,
    );
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let pos = fixture
        .cursor_pos
        .map(|(file_id, pos)| FilePosition { file_id, pos })
        .unwrap();
    let items = analysis
        .snapshot()
        .completions(pos, None, true)
        .unwrap()
        .unwrap();
    let item = items
        .iter()
        .find(|i| i.label == "my_rule")
        .expect("expected my_rule completion");
    assert!(item.is_snippet);
}

fn module_items(source: &str) -> Vec<super::CompletionItem> {
    let (mut analysis, loader) = Analysis::new_for_test();
    analysis.set_module_registry(std::sync::Arc::new(crate::FakeModuleRegistry {
        modules: vec!["registry_only".into(), "shared".into()],
        resolved: [(
            "local_dep".into(),
            pesto_bazel::bzlmod::ResolvedModuleVersion {
                version: "2.3.4".into(),
                is_direct: true,
                required_by: Vec::new(),
            },
        )]
        .into(),
        ..Default::default()
    }));
    let mut fixture = crate::Fixture::new(&mut analysis.db);
    fixture.add_file_with_options(
        &mut analysis.db,
        "//:MODULE.bazel",
        source,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let (file_id, pos) = fixture.cursor_pos.unwrap();
    analysis
        .snapshot()
        .completions(FilePosition { file_id, pos }, None, false)
        .unwrap()
        .unwrap()
}

#[test]
fn completion_contract_load_and_module_handle_missing_candidates_differently() {
    let (analysis, fixture) = Analysis::from_single_file_fixture("load('//pkg:$0', 'sym')");
    let (file_id, pos) = fixture.cursor_pos.unwrap();
    assert!(
        analysis
            .snapshot()
            .completions(FilePosition { file_id, pos }, None, false)
            .unwrap()
            .is_none()
    );
    assert!(module_items("include('//pkg:$0')").is_empty());
    assert!(module_items("use_extension('//pkg:$0', 'ext')").is_empty());
}

#[test]
fn completion_contract_extension_repo_preserves_at_sign_and_filter() {
    let source = "bazel_dep(name='shared', repo_name='tools')\nuse_extension('@to$0old', 'ext')";
    let items = module_items(source);
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.label, "@tools//");
    assert_eq!(item.filter_text.as_deref(), Some("@tools//"));
    assert_eq!(item.detail.as_deref(), Some("bazel_dep"));
    let Some(super::CompletionMode::TextEdit(super::Edit::TextEdit(edit))) = &item.mode else {
        panic!("{item:?}");
    };
    assert_eq!(
        &source.replace("$0", "")[std::ops::Range::<usize>::from(edit.range)],
        "toold"
    );
    assert_eq!(edit.new_text, "tools//");
}

#[test]
fn completion_contract_override_ranks_declared_names_and_uses_resolved_version() {
    let items = module_items(
        "bazel_dep(name='shared')\nbazel_dep(name='local_dep')\nsingle_version_override(module_name='$0')",
    );
    assert_eq!(items.len(), 3);
    for label in ["local_dep", "shared"] {
        let item = items.iter().find(|i| i.label == label).unwrap();
        assert_eq!(item.detail.as_deref(), Some("declared in MODULE.bazel"));
        assert_eq!(item.relevance, CompletionRelevance::Ranked(0));
    }
    let registry = items.iter().find(|i| i.label == "registry_only").unwrap();
    assert_eq!(registry.relevance, CompletionRelevance::Ranked(1));
    let items = module_items("single_version_override(module_name='local_dep', version='2.$0')");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].label, "2.3.4");
    assert_eq!(items[0].detail.as_deref(), Some("resolved"));
}

#[test]
fn completion_contract_only_unused_named_parameters_are_offered() {
    let (analysis, fixture) = Analysis::from_single_file_fixture(
        "def configure(first, second, *args, **kwargs):\n    pass\nconfigure(first=1, $0)",
    );
    let (file_id, pos) = fixture.cursor_pos.unwrap();
    let items = analysis
        .snapshot()
        .completions(FilePosition { file_id, pos }, None, true)
        .unwrap()
        .unwrap();
    let params: Vec<_> = items
        .iter()
        .filter(|item| item.relevance == CompletionRelevance::Parameter)
        .collect();
    assert_eq!(params.len(), 1, "{params:?}");
    assert_eq!(params[0].label, "second=");
    assert_eq!(
        params[0].mode,
        Some(super::CompletionMode::InsertText("second = ".into()))
    );
    assert!(!params[0].is_snippet);
}

#[test]
fn test_module_bazel_completions() {
    use std::collections::HashMap;
    use std::sync::Arc;

    use pesto_bazel::bzlmod::ModuleMetadata;
    use pesto_bazel::bzlmod::ResolvedModuleVersion;

    let (mut analysis, loader) = Analysis::new_for_test();
    analysis.set_module_registry(Arc::new(crate::FakeModuleRegistry {
        modules: vec!["bazel_skylib".to_string(), "rules_rust".to_string()],
        metadata: HashMap::from([(
            "rules_rust".to_string(),
            ModuleMetadata {
                name: "rules_rust".to_string(),
                homepage: Some("https://github.com/bazelbuild/rules_rust".to_string()),
                repository: vec!["github:bazelbuild/rules_rust".to_string()],
                versions: vec![
                    "0.76.0".to_string(),
                    "0.75.0".to_string(),
                    "0.74.0".to_string(),
                ],
                yanked_versions: HashMap::from([("0.75.0".to_string(), "broken".to_string())]),
            },
        )]),
        resolved: HashMap::from([(
            "rules_rust".to_string(),
            ResolvedModuleVersion {
                version: "0.76.0".to_string(),
                is_direct: true,
                required_by: Vec::new(),
            },
        )]),
        ext_repos: HashMap::from([(
            (
                "@rules_rust//rust:extensions.bzl".to_string(),
                "rust".to_string(),
            ),
            vec!["rust_toolchains".to_string()],
        )]),
    }));

    let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
    let mod_name_id = fixture.add_file_with_options(
        &mut analysis.db,
        "//:MODULE.bazel",
        r#"bazel_dep(name = "ru$0", version = "0.74.0")"#,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_name = fixture.cursor_pos.unwrap().1;
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let name_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: mod_name_id,
                pos: pos_name,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert!(name_items.iter().any(|i| i.label == "rules_rust"));
    assert!(name_items.iter().any(|i| i.label == "bazel_skylib"));

    let mut fixture2 = pesto_hir::Fixture::new(&mut analysis.db);
    let mod_ver_id = fixture2.add_file_with_options(
        &mut analysis.db,
        "//:ver.MODULE.bazel",
        r#"bazel_dep(name = "rules_rust", version = "0.7$0")"#,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_ver = fixture2.cursor_pos.unwrap().1;
    loader.add_files_from_fixture(&analysis.db, &fixture2);
    let ver_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: mod_ver_id,
                pos: pos_ver,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    let v76 = ver_items.iter().find(|i| i.label == "0.76.0").unwrap();
    let v75 = ver_items.iter().find(|i| i.label == "0.75.0").unwrap();
    assert!(v76.detail.as_deref().unwrap().contains("latest"));
    assert!(v76.detail.as_deref().unwrap().contains("resolved"));
    assert!(v75.detail.as_deref().unwrap().contains("yanked"));
    assert!(v76.sort_text() < v75.sort_text());

    let mut fixture3 = pesto_hir::Fixture::new(&mut analysis.db);
    let use_repo_id = fixture3.add_file_with_options(
        &mut analysis.db,
        "//:repo.MODULE.bazel",
        r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(rust, "$0")
"#,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_repo = fixture3.cursor_pos.unwrap().1;
    loader.add_files_from_fixture(&analysis.db, &fixture3);
    let repo_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: use_repo_id,
                pos: pos_repo,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert!(repo_items.iter().any(|i| i.label == "rust_toolchains"));
}

#[test]
fn test_use_extension_and_use_repo_rich_completions() {
    use std::collections::HashMap;
    use std::sync::Arc;

    let (mut analysis, loader) = Analysis::new_for_test();
    analysis.set_module_registry(Arc::new(crate::FakeModuleRegistry {
        ext_repos: HashMap::from([(
            (
                "@rules_rust//rust:extensions.bzl".to_string(),
                "rust".to_string(),
            ),
            vec!["rust_toolchains".to_string(), "rust_host".to_string()],
        )]),
        ..Default::default()
    }));

    let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
    fixture.add_file_with_options(
        &mut analysis.db,
        "@rules_rust//rust:extensions.bzl",
        r#"
def _impl(ctx):
    pass

my_ext = _impl
"#,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Bzl,
            is_external: true,
        },
    );
    let mod_id = fixture.add_file_with_options(
        &mut analysis.db,
        "//:empty.MODULE.bazel",
        r#"
bazel_dep(name = "rules_rust", version = "0.76.0")
rust = use_extension("$0", "rust")
rust.toolchain(name = "custom_tc")
use_repo(rust, "rust_toolchains")
register_toolchains("")
"#,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_empty_bzl = fixture.cursor_pos.unwrap().1;
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let bzl_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: mod_id,
                pos: pos_empty_bzl,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert!(bzl_items.iter().any(|i| i.label == "//"));
    assert!(bzl_items.iter().any(|i| i.label == "@rules_rust//"));

    // Extension symbol completion preserves unknown-typed public symbols.
    let sym_code = r#"rust = use_extension("@rules_rust//rust:extensions.bzl", "")"#;
    let sym_id = fixture.add_file_with_options(
        &mut analysis.db,
        "//:sym.MODULE.bazel",
        sym_code,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_sym = pesto_syntax::TextSize::from(sym_code.rfind('"').unwrap() as u32);
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let sym_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: sym_id,
                pos: pos_sym,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert!(sym_items.iter().any(|i| i.label == "my_ext"));

    // use_repo skips already-imported repo and includes tag-declared repo.
    let ur_code = r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
rust.toolchain(name = "custom_tc")
use_repo(rust, "rust_toolchains", "")
"#;
    let ur_id = fixture.add_file_with_options(
        &mut analysis.db,
        "//:ur.MODULE.bazel",
        ur_code,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_ur = pesto_syntax::TextSize::from(ur_code.rfind('"').unwrap() as u32);
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let ur_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: ur_id,
                pos: pos_ur,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert!(!ur_items.iter().any(|i| i.label == "rust_toolchains"));
    assert!(ur_items.iter().any(|i| i.label == "rust_host"));
    assert!(ur_items.iter().any(|i| i.label == "custom_tc"));

    // use_repo proxy arg boosts extension proxy variable.
    let proxy_code = r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(r)
"#;
    let proxy_id = fixture.add_file_with_options(
        &mut analysis.db,
        "//:proxy.MODULE.bazel",
        proxy_code,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_proxy = pesto_syntax::TextSize::from(proxy_code.rfind(')').unwrap() as u32);
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let proxy_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: proxy_id,
                pos: pos_proxy,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    let rust_item = proxy_items.iter().find(|i| i.label == "rust").unwrap();
    assert!(
        rust_item
            .detail
            .as_deref()
            .unwrap()
            .contains("module_extension_proxy")
    );

    // register_toolchains suggests @repo//:all for visible repos.
    let tc_code = r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(rust, "rust_toolchains")
register_toolchains("")
"#;
    let tc_id = fixture.add_file_with_options(
        &mut analysis.db,
        "//:tc.MODULE.bazel",
        tc_code,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Module,
            is_external: false,
        },
    );
    let pos_tc = pesto_syntax::TextSize::from(tc_code.rfind('"').unwrap() as u32);
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let tc_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: tc_id,
                pos: pos_tc,
            },
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert!(tc_items.iter().any(|i| i.label == "@rust_toolchains//:all"));
}

#[test]
fn test_type_comment_and_annotation_completions() {
    let mut analysis = Analysis::new_for_test().0;
    let mut fixture = crate::Fixture::new(&mut analysis.db);
    let code = r#"
MyCustomInfo = provider(fields = ["x"])

def f(a: $0):
    pass
"#;
    let file_id = fixture.add_file_with_options(
        &mut analysis.db,
        "defs.bzl",
        code,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Bzl,
            is_external: false,
        },
    );
    let (_, pos) = fixture.cursor_pos.unwrap();
    let items = analysis
        .snapshot()
        .completions(FilePosition { file_id, pos }, Some(":".to_string()), false)
        .unwrap()
        .expect("expected type annotation completions");
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    for expected in ["Optional", "Union", "Any", "None", "depset", "MyCustomInfo"] {
        assert!(
            labels.contains(&expected),
            "missing {expected} in {labels:?}"
        );
    }
}

#[test]
fn test_build_package_file_completions() {
    struct PkgDirLoader(std::path::PathBuf);
    impl crate::FileLoader for PkgDirLoader {
        fn load_file(
            &self,
            _path: &str,
            _from: crate::FileId,
        ) -> anyhow::Result<Option<crate::LoadFileResult>> {
            Ok(None)
        }
        fn resolve_path(
            &self,
            _path: &str,
            _from: crate::FileId,
        ) -> anyhow::Result<Option<pesto_common::ResolvedPath>> {
            Ok(None)
        }
        fn list_load_candidates(
            &self,
            _path: &str,
            _from: crate::FileId,
        ) -> anyhow::Result<Option<Vec<pesto_common::LoadItemCandidate>>> {
            Ok(None)
        }
        fn resolve_build_file(&self, _file_id: crate::FileId) -> Option<String> {
            Some(String::new())
        }
        fn resolve_file_label(&self, _file_id: crate::FileId) -> Option<String> {
            None
        }
        fn resolve_package_dir(&self, _file_id: crate::FileId) -> Option<std::path::PathBuf> {
            Some(self.0.clone())
        }
    }

    let tmp = std::env::temp_dir().join(format!("pesto_pkg_file_comp_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("sub")).unwrap();
    std::fs::create_dir_all(tmp.join("subpkg")).unwrap();
    std::fs::write(tmp.join("BUILD.bazel"), "").unwrap();
    std::fs::write(tmp.join("foo.cc"), "").unwrap();
    std::fs::write(tmp.join("sub/bar.h"), "").unwrap();
    std::fs::write(tmp.join(".hidden"), "").unwrap();
    std::fs::write(tmp.join("subpkg/BUILD"), "").unwrap();
    std::fs::write(tmp.join("subpkg/ignored.cc"), "").unwrap();

    let mut analysis = Analysis::new(
        std::sync::Arc::new(PkgDirLoader(tmp.clone())),
        crate::InferenceOptions::default(),
    );
    let file_id = crate::FileId(0);
    let src = "cc_library(name = \"lib\", srcs = [\"$0\"], visibility = [\"$0\"])";
    let srcs_pos = pesto_syntax::TextSize::from(src.find("$0").unwrap() as u32);
    let vis_pos = pesto_syntax::TextSize::from((src.rfind("$0").unwrap() - 2) as u32);
    let clean = src.replace("$0", "");
    let mut change = crate::Change::default();
    change.create_file(
        file_id,
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Build,
            is_external: false,
        },
        clean,
    );
    analysis.apply_change(change);

    let items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id,
                pos: srcs_pos,
            },
            None,
            false,
        )
        .unwrap()
        .expect("expected package file completions");
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(labels.contains(&"foo.cc"), "{labels:?}");
    assert!(labels.contains(&"sub/bar.h"), "{labels:?}");
    assert!(!labels.contains(&"BUILD.bazel"), "{labels:?}");
    assert!(!labels.contains(&".hidden"), "{labels:?}");
    assert!(!labels.contains(&"subpkg/ignored.cc"), "{labels:?}");

    let vis_items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id,
                pos: vis_pos,
            },
            None,
            false,
        )
        .unwrap();
    assert!(
        vis_items.is_none(),
        "expected no file completions in visibility: {vis_items:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn auto_imports_do_not_load_transitive_repositories() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = crate::Fixture::new(&mut analysis.db);
    let info = pesto_common::FileInfo {
        api_context: pesto_bazel::APIContext::Bzl,
        is_external: false,
    };
    let file_id =
        fixture.add_file_with_options(&mut analysis.db, "//:main.bzl", "my_$0", info.clone());
    let (_, pos) = fixture.cursor_pos.unwrap();
    fixture.add_file_with_options(
        &mut analysis.db,
        "@npm//:defs.bzl",
        "load(\"@generated//:defs.bzl\", \"impl\")\nmy_alias = impl\n",
        pesto_common::FileInfo {
            is_external: true,
            ..info.clone()
        },
    );
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let transitive = pesto_common::FileId(999);
    loader.0.insert(
        "@generated//:defs.bzl".into(),
        crate::LoadFileResult {
            file_id: transitive,
            info,
            contents: Some("def impl(): pass\n".into()),
        },
    );
    let snapshot = analysis.snapshot();
    let items = snapshot
        .completions(FilePosition { file_id, pos }, None, false)
        .unwrap()
        .unwrap();
    assert!(
        items
            .iter()
            .any(|item| item.label == "my_alias" && !item.additional_text_edits.is_empty())
    );
    assert!(
        snapshot.file_contents(transitive).unwrap().is_none(),
        "eager inference read a transitive repository just to offer an import"
    );
}

#[test]
fn test_auto_import_completions() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = crate::Fixture::new(&mut analysis.db);
    let main_id = fixture.add_file_with_options(
        &mut analysis.db,
        "//:main.bzl",
        "my_$0",
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Bzl,
            is_external: false,
        },
    );
    let (_, pos) = fixture.cursor_pos.unwrap();
    fixture.add_file_with_options(
        &mut analysis.db,
        "//:defs.bzl",
        "def my_helper():\n    pass\n\ndef _private_helper():\n    pass\n",
        pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Bzl,
            is_external: false,
        },
    );
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let items = analysis
        .snapshot()
        .completions(
            FilePosition {
                file_id: main_id,
                pos,
            },
            None,
            false,
        )
        .unwrap()
        .expect("expected auto-import completions");
    let helper = items
        .iter()
        .find(|i| i.label == "my_helper")
        .expect("expected my_helper auto-import");
    assert!(!helper.additional_text_edits.is_empty());
    assert!(
        helper.additional_text_edits[0]
            .new_text
            .contains("load(\"//:defs.bzl\", \"my_helper\")")
    );
    assert!(!items.iter().any(|i| i.label == "_private_helper"));
}
