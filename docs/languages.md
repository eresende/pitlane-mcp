# Languages and Symbol Kinds

This page describes the language coverage exposed by `pitlane-mcp`.

## Supported Languages

| Language | Extensions | Symbol kinds |
|---|---|---|
| Rust | `.rs` | function, method, struct, enum, trait, impl, mod, macro, const, type alias |
| Python | `.py` | function, method, class |
| JavaScript | `.js`, `.jsx`, `.mjs`, `.cjs` | function, class, method |
| TypeScript | `.ts`, `.tsx`, `.mts`, `.cts` | function, class, method, interface, type alias, enum |
| Svelte | `.svelte` | function, class, method, interface, type alias, enum |
| C | `.c`, `.h` (header language resolved by project evidence) | function, struct, enum, type alias, macro |
| C++ | `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hxx`, `.hh`, `.ipp`, `.tpp`, `.inl` | function, method, class, struct, enum, type alias, macro |
| Go | `.go` | function, method, struct, interface, type alias |
| Java | `.java` | class, interface, enum, method |
| C# | `.cs` | class, struct, interface, enum, method, type alias |
| Bash | `.sh`, `.bash` | function |
| Ruby | `.rb` | class, module, method |
| Swift | `.swift` | class, struct, enum, protocol, method, function, init, type alias |
| Objective-C | `.m`, `.mm` | class, protocol, method, function, type alias |
| PHP | `.php` | class, interface, enum, method, function |
| Zig | `.zig` | function, method, struct, enum, const |
| Lua | `.luau`, `.lua` | function, method, type alias |
| Kotlin | `.kt`, `.kts` | class, interface, enum, object, function, method, type alias |
| Solidity | `.sol` | contract, interface, library, function, method, modifier, constructor, event, error, struct, enum |

## Notes

- TypeScript declaration files (`.d.ts`, `.d.mts`, `.d.cts`) are skipped automatically.
- C/C++ headers: `.h` is language-neutral. It is classified as C++ when an eligible project file has a C++ extension (`.cpp`, `.cc`, `.cxx`, `.hpp`, `.hxx`, `.hh`, `.ipp`, `.tpp`, `.inl`, `.cu`, `.cuh`) anywhere in the tree, and as C otherwise; with no evidence it stays C. The indexer applies the file-size limit, built-in exclusions, project ignore rules and configured exclude patterns before choosing the header language. The `language` filter follows the same rule, so `language=cpp` includes `.h` in a C++ project and `language=c` includes it in a C project. Pure C projects keep C header classification.
- The rule is applied consistently by indexing, incremental re-indexing (adding the first or removing the last C++ source reclassifies existing headers), and the `language` filters. Persisted indexes record the rule version and are invalidated when it changes.
- CUDA: `.cu`/`.cuh` are indexed syntactically as C++ only. This is not CUDA semantic support — no device/host distinction, kernel launch syntax or CUDA headers are understood.
- Svelte indexing covers embedded `<script>` and `<script lang="ts">` blocks only. Template and style sections are not indexed.
- Coverage is intentionally symbol-oriented rather than full semantic compilation. The goal is practical navigation for agents, not a full compiler front-end.

## C and C++ navigation graph

The graph parses each source file once, including inline definitions in headers. It uses call expressions, explicit qualification and simple by-value receiver declarations to identify candidate targets. Type mentions and identifier uses produce reference edges. Comments, strings and declaration names do not produce calls. When parsing fails, the graph omits those sites.

Multiple matching targets produce ambiguous references. Unknown receivers, indirect calls and recognized virtual methods remain unresolved. The graph does not expand macros, instantiate templates, infer arbitrary receiver types or determine dynamic dispatch. It recognizes explicit qualified operator calls and selected constructor forms. Infix operators alone cannot establish an overload. The resolver uses indexed scope, include visibility and file-local linkage.

### Include visibility

Without a compilation database, the graph checks the including file's directory first for quoted directives, then the project root. Angle brackets use the project root as a possible match. Paths are normalized lexically and must identify an indexed C-family file. Each include records its source line, directive text, kind, conditional status and optional target. Revision analysis uses the same lookup within the snapshot, including forwarding headers with no symbols.

The graph caches each translation unit's transitive include closure during a build. Cycles terminate when a file is revisited. A header can participate in several translation units. If their visible candidates differ, the graph retains the alternatives as ambiguous references. A standalone header can resolve calls to its own definitions, while cross-file targets depend on the missing context.

Missing headers, system includes, macro-generated paths and conditional directives leave the translation unit incomplete. Possible calls retain reference evidence and the unresolved reason `incomplete_include_context`. An unobserved declaration may come from unavailable source or compiler configuration. The graph does not expand macros or evaluate preprocessor conditions. See [compilation database support](configuration.md#c-and-c-compilation-databases) for configured include paths.

Run `cargo bench --bench indexing -- cpp_includes` to measure graph builds for cycles of 128 and 1,024 headers, with equally many unrelated definitions of the same name and 64 callers.

## C and C++ declarations

C prototypes, C++ free functions and methods, and standalone named type forward
declarations are indexed alongside definitions. C++ methods include constructors,
destructors, operators and pure virtual methods. Function-pointer variables are
excluded. The parser visits available preprocessor branches without evaluating
conditions, so mutually exclusive declarations can appear together.

Symbol search, file outlines and symbol reads report `role` as `declaration`
or `definition` for C and C++. Other languages report `unknown`. Function
signatures retain multiline parameters, C++ template prefixes, qualifiers and
pure virtual specifiers. The trailing semicolon and implementation body are
omitted.

The graph links each declaration to a unique matching definition in both
directions with reference edges. Repeated prototypes keep their own IDs and
locations. Calls to a linked declaration resolve to the definition. A call
with only an external or unsupported declaration remains unresolved.

Matching requires the same language, symbol kind and qualified name. For
functions and methods, the parser compares signature tokens after removing
comments, parameter names, default expressions and declaration-only modifiers
such as `virtual`. Return types, parameter types, pointers, references and
method qualifiers such as `const &` remain significant. Free functions with
static linkage and symbols in anonymous scopes match only within one file.
Type forward declarations use the qualified name and kind. Templates,
complex declarators and C prototypes with unspecified parameters can remain
unsupported. The matcher does not resolve type aliases or evaluate macros.

Symbol reads expose `declaration_link` as `{"linked":"definition-id"}`,
`"ambiguous"` for multiple definitions, `"external"` when no compatible
definition is indexed, or `"unsupported"` when the signature cannot be
matched safely.

## C and C++ scope and symbol IDs

C++ qualified names include enclosing namespaces and nested types, such as
`net::http::Client::send`. Relative out-of-class names inherit the enclosing
namespace. Anonymous namespace blocks in the same file and parent scope share
the component `(anonymous namespace)`. Anonymous classes and structs use
one-based source order per parent and kind, such as `(anonymous struct 1)`.
Macros retain their preprocessing names.

The index assigns each C++ occurrence an ID of the form
`path::qualified#kind@digest:ordinal`. The digest is the first 128 bits of
BLAKE3 over the trimmed source header. Function headers include template
prefixes, parameters and qualifiers through the start of the body or constructor
initializer list. The one-based ordinal counts identical headers with the same
path, qualified name and kind in source order. This keeps overloads and repeated
definitions separately discoverable. Declarations add `:decl` before the
ordinal so adding a prototype does not renumber the corresponding definition.
C functions and forward declarations use the same occurrence format.

Unrelated line insertions and body edits preserve IDs. Header spelling changes
can change the digest. Inserting an identical occurrence or an earlier anonymous
type of the same kind can shift subsequent ordinals. Identity is syntactic, so
different spellings of equivalent C++ types may produce different IDs.

After upgrading, run `ensure_project_ready` or `index_project` to rebuild
older caches. Schema 10 stores declaration links, include visibility and build context.
A fresh index is required.
Refresh saved C function IDs and C++ IDs from the new index.

## C++ graph validation

Run `cargo bench --bench indexing -- cpp_` for repeated names, overloads and
cyclic include graphs. The overload fixture holds the caller fixed and grows
the candidate set. The include fixture checks that all 64 callers retain
outgoing edges. These benchmarks measure graph construction after indexing.

A local release build on Linux, using Criterion's quick mode, measured the
following graph times with the same overload fixture on both builds. These
are single-run estimates. Small projects pay for syntax parsing even when
few candidates share a name.

| Candidates | Previous lexical graph | AST and include-aware graph |
| ---: | ---: | ---: |
| 16 | 60 µs | 174 µs |
| 64 | 1.27 ms | 0.60 ms |
| 256 | 49.9 ms | 2.35 ms |

The cyclic include fixture took 3.76 ms for 128 headers and 30.6 ms for
1,024 headers. The graph retains uncertainty for ambiguous overloads,
unavailable includes and unsupported dispatch. It does not instantiate
templates or perform compiler-level type inference.

### File size and parser memory

With embeddings disabled, `pitlane index bench/repos/leveldb --force` on
LevelDB revision `99b3c03b3284f5886f9ef9a4ef703d57373e61be` indexed 132
files and 2,498 symbols in 0.63 seconds. GNU time reported a peak resident
set of 91,436 KiB. The largest C++ source was 71,564 bytes. This run does
not measure deeply nested templates or generated headers.

The indexer skips source files larger than 1 MiB. A boundary check indexed
a 1,048,576-byte C++ file and skipped a 1,048,577-byte file. Large generated
headers can therefore leave references unresolved. Parsing uses up to 16
workers with 64 MiB stack reservations each to accommodate deep syntax
trees. The 1 GiB maximum stack reservation is virtual address space.
Actual resident memory depends on stack use, source text and syntax trees.
