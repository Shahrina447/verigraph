//! Single owner of language knowledge: which file extensions Verigraph
//! indexes, the language label stored in `files.language`, how each language
//! renders in slice markdown fences, whether its imports resolve module-style,
//! plus the string constants for node/edge/ref kinds, source tiers and
//! confidences, and every tuning number that used to live inline at call sites.

// ---------------------------------------------------------------------------
// Language registry
// ---------------------------------------------------------------------------

/// One indexed language surface. `extensions` are file extensions without the
/// leading dot; `language` is the `files.language` label; `fence` is the
/// markdown code-fence tag used by slice rendering; `module_style` marks
/// languages whose import specifiers are path-like (./x, ../x, @/x).
pub struct LangSpec {
    pub extensions: &'static [&'static str],
    pub language: &'static str,
    pub fence: &'static str,
    pub module_style: bool,
}

/// `python` first so `language_for_extension` reports the canonical label for
/// the shared `.py` extension (JS grammars reuse several extensions).
pub const LANGUAGES: &[LangSpec] = &[
    LangSpec {
        extensions: &["py"],
        language: "python",
        fence: "python",
        module_style: false,
    },
    LangSpec {
        extensions: &["ts"],
        language: "typescript",
        fence: "ts",
        module_style: true,
    },
    LangSpec {
        extensions: &["tsx"],
        language: "tsx",
        fence: "tsx",
        module_style: true,
    },
    LangSpec {
        extensions: &["js", "mjs", "cjs"],
        language: "javascript",
        fence: "js",
        module_style: true,
    },
    LangSpec {
        extensions: &["jsx"],
        language: "jsx",
        fence: "jsx",
        module_style: true,
    },
    LangSpec {
        extensions: &["rs"],
        language: "rust",
        fence: "rust",
        module_style: true,
    },
    LangSpec {
        extensions: &["c", "h"],
        language: "c",
        fence: "c",
        module_style: false,
    },
];

/// Every extension Verigraph parses, from the registry alone.
pub fn indexed_extensions() -> Vec<&'static str> {
    LANGUAGES
        .iter()
        .flat_map(|spec| spec.extensions.iter().copied())
        .collect()
}

/// True when Verigraph indexes files with this extension (no leading dot).
pub fn is_indexed_extension(ext: &str) -> bool {
    LANGUAGES.iter().any(|spec| spec.extensions.contains(&ext))
}

/// Language label for an extension, if indexed.
pub fn language_for_extension(ext: &str) -> Option<&'static str> {
    LANGUAGES
        .iter()
        .find(|spec| spec.extensions.contains(&ext))
        .map(|spec| spec.language)
}

/// Markdown fence tag for a repo-relative file path.
pub fn fence_for_path(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    LANGUAGES
        .iter()
        .find(|spec| spec.extensions.contains(&ext))
        .map(|spec| spec.fence)
        .unwrap_or("text")
}

/// True when a repo-relative file path belongs to a module-style language
/// (path-like import specifiers and extension/index candidate resolution).
pub fn is_module_style_path(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("");
    LANGUAGES
        .iter()
        .any(|spec| spec.module_style && spec.extensions.contains(&ext))
}

/// Candidate file suffixes tried when resolving module-style specifiers.
pub const MODULE_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs"];

/// Candidate module file names tried for each base (flat file then barrel).
pub fn module_candidates_for_base(base: &str) -> Vec<String> {
    let mut out = Vec::new();
    for ext in MODULE_EXTENSIONS {
        out.push(format!("{base}.{ext}"));
        out.push(format!("{base}/index.{ext}"));
    }
    // Legacy layout prefixes are only candidates; resolution checks the real
    // indexed file set, so these never invent files that do not exist.
    if !base.starts_with("src/") {
        for ext in MODULE_EXTENSIONS {
            out.push(format!("src/{base}.{ext}"));
            out.push(format!("src/{base}/index.{ext}"));
        }
    }
    out
}

/// Rust module candidate files for a `::`-separated module path.
pub fn rust_module_candidates(base: &str) -> Vec<String> {
    vec![
        format!("{base}.rs"),
        format!("{base}/mod.rs"),
        format!("src/{base}.rs"),
        format!("src/{base}/mod.rs"),
    ]
}

// ---------------------------------------------------------------------------
// Language labels (single owner for `files.language` values)
// ---------------------------------------------------------------------------

pub const LANGUAGE_PYTHON: &str = "python";
pub const LANGUAGE_TYPESCRIPT: &str = "typescript";
pub const LANGUAGE_TSX: &str = "tsx";
pub const LANGUAGE_JAVASCRIPT: &str = "javascript";
pub const LANGUAGE_JSX: &str = "jsx";
pub const LANGUAGE_RUST: &str = "rust";
pub const LANGUAGE_C: &str = "c";
pub const LANGUAGE_CONFIG: &str = "config";
pub const JSX_COMPONENT_REF_PREFIX: &str = "__verigraph_jsx_component__::";

// ---------------------------------------------------------------------------
// Node / edge / ref kind constants (single owner, compile-checked)
// ---------------------------------------------------------------------------

pub mod kinds {
    pub const NODE_FILE: &str = "file";
    pub const NODE_CLASS: &str = "class";
    pub const NODE_FUNC: &str = "func";
    pub const NODE_INTERFACE: &str = "interface";
    pub const NODE_TYPE: &str = "type";
    pub const NODE_FIELD: &str = "field"; // exported const / module-level variable
    pub const NODE_CONFIG: &str = "config";

    pub const EDGE_CALLS: &str = "calls";
    pub const EDGE_IMPORTS: &str = "imports";
    pub const EDGE_SYMBOL_IMPORT: &str = "symbol_import";
    pub const EDGE_INHERITS: &str = "inherits";

    /// Semantic edge kinds — the only kinds that count toward B1 scoring.
    pub const SEMANTIC: &[&str] = &["calls", "imports", "symbol_import", "inherits"];

    pub fn is_semantic(kind: &str) -> bool {
        SEMANTIC.contains(&kind)
    }

    pub const REF_CALLS: &str = "calls";
    pub const REF_INHERITS: &str = "inherits";

    pub const ASSET_DEPENDS_ON: &str = "depends_on";
    pub const ASSET_ENTRYPOINT: &str = "entrypoint";
    pub const ASSET_BASE_IMAGE: &str = "base_image";
    pub const ASSET_EXPOSES_PORT: &str = "exposes_port";

    pub const TIER_AST_SCOPE: &str = "ast_scope";
    pub const TIER_SCIP: &str = "scip";

    /// Confidence tiers for call-edge resolution, from strongest to weakest.
    ///
    /// These are stored in `edges.confidence` and exposed through the MCP
    /// search/slice tools so agents and the verifier can filter by reliability.
    ///
    /// | Tier | Meaning |
    /// |------|---------|
    /// | 1.0  | SCIP compiler-resolved (ground truth) |
    /// | 0.95 | Exact same-file or import-bound match (direct definition) |
    /// | 0.95 | Typed-receiver match (annotation inference resolved the type) |
    /// | 0.80 | Same-package unique match (directory-scoped) |
    /// | 0.50 | Global unique bare-name fallback (weakest; repo-wide unique) |
    pub const CONF_SCIP: f64 = 1.0;
    pub const CONF_EXACT: f64 = 0.95; // same-file / import-bound exact match
    pub const CONF_AST_SCOPE: f64 = 0.95; // alias kept for existing callers
    pub const CONF_TYPED: f64 = 0.95; // typed-receiver / annotation match
    pub const CONF_PKG: f64 = 0.80; // same-package unique match
    pub const CONF_GLOBAL: f64 = 0.50; // global unique bare-name fallback
}

// ---------------------------------------------------------------------------
// Tuning constants (previously inline magic numbers)
// ---------------------------------------------------------------------------

pub mod tuning {
    /// Default context-slice token budget (CLI and MCP share this).
    pub const DEFAULT_SLICE_BUDGET: usize = 1200;
    /// Default BFS hop distance for slices.
    pub const DEFAULT_SLICE_HOPS: usize = 2;
    /// Default trace depth for caller/callee tools.
    pub const DEFAULT_TRACE_DEPTH: usize = 3;
    /// Default result limit for symbol search / analysis tools.
    pub const DEFAULT_SEARCH_LIMIT: usize = 10;
    pub const DEFAULT_ANALYSIS_LIMIT: usize = 50;
    /// FTS candidate ceiling fed into hybrid RRF fusion.
    pub const FTS_FUSION_CANDIDATES: i64 = 25;
    /// Config sub-budget appended when `include_configs` is set.
    pub const CONFIG_SUB_BUDGET_TOKENS: usize = 200;
    pub const CONFIG_MAX_REFS: usize = 5;
    pub const CONFIG_FETCH_LIMIT: usize = 50;
    /// Embedding node text: docstring truncation length.
    pub const EMBED_DOC_MAX_CHARS: usize = 256;
    /// Reciprocal Rank Fusion smoothing constant.
    pub const RRF_K: f32 = 60.0;
    /// Resolver: max module/barrel re-export recursion depth.
    pub const RESOLVE_MAX_DEPTH: usize = 5;
    /// Resolver: max inheritance BFS depth for self/super lookups.
    pub const INHERIT_MAX_DEPTH: usize = 8;
    /// SQLite caps ATTACHed databases (bundled build: 10); flush in groups of 8.
    pub const ATTACH_GROUP_SIZE: usize = 8;
    /// File watcher debounce window.
    pub const WATCH_DEBOUNCE_MS: u64 = 250;
}

// ---------------------------------------------------------------------------
// External boundary: roots that never resolve inside a repository
// ---------------------------------------------------------------------------

/// Module roots that are external to any indexed repository. Resolution
/// attempts against them are skipped before any lookup so they never pollute
/// dropped counts or waste candidate generation. Repo package roots that are
/// common collision risks (such as `django` and `requests`) stay excluded.
pub mod external {
    const PYTHON_ROOTS: &[&str] = &[
        // ── Standard library ─────────────────────────────────────────────────
        "os",
        "sys",
        "json",
        "re",
        "math",
        "time",
        "typing",
        "collections",
        "functools",
        "itertools",
        "pathlib",
        "subprocess",
        "logging",
        "datetime",
        "unittest",
        "pytest",
        "dataclasses",
        "enum",
        "copy",
        "io",
        "abc",
        "contextlib",
        "warnings",
        "hashlib",
        "uuid",
        "tempfile",
        "shutil",
        "glob",
        "textwrap",
        "inspect",
        "traceback",
        "types",
        "string",
        "random",
        "socket",
        "threading",
        "multiprocessing",
        "queue",
        "ctypes",
        "platform",
        "statistics",
        "decimal",
        "fractions",
        "secrets",
        "struct",
        "weakref",
        "gc",
        "signal",
        "atexit",
        "pprint",
        "difflib",
        "calendar",
        "locale",
        "gettext",
        "argparse",
        "configparser",
        "csv",
        "sqlite3",
        "xml",
        "html",
        "http",
        "email",
        "smtplib",
        "ftplib",
        "urllib",
        "ssl",
        "base64",
        "binascii",
        "codecs",
        "unicodedata",
        "dis",
        "ast",
        "token",
        "tokenize",
        "linecache",
        "pkgutil",
        "importlib",
        "zipfile",
        "tarfile",
        "gzip",
        "bz2",
        "lzma",
        "pickle",
        "shelve",
        "dbm",
        "heapq",
        "bisect",
        "array",
        "concurrent",
        "selectors",
        "mmap",
        // ── Popular third-party packages safe to treat as always-external ─────
        // (Never the repo being indexed — unlike django/requests/flask which
        //  can be the indexed repo itself. These are infrastructure packages.)
        "aiohttp",
        "aiofiles",
        "aiosignal",
        "aiodns",
        "attr",
        "attrs",
        "babel",
        "boto3",
        "botocore",
        "celery",
        "click",
        "colorama",
        "cryptography",
        "cv2",
        "dotenv",
        "httpx",
        "httpcore",
        "jinja2",
        "jwt",
        "kombu",
        "multidict",
        "numpy",
        "np",
        "pandas",
        "pd",
        "packaging",
        "paramiko",
        "passlib",
        "PIL",
        "pkg_resources",
        "pydantic",
        "pymongo",
        "psycopg2",
        "psutil",
        "fastapi",
        "flask",
        "setuptools",
        "six",
        "sqlalchemy",
        "toml",
        "tomllib",
        "tqdm",
        "twisted",
        "ujson",
        "urllib3",
        "voluptuous",
        "werkzeug",
        "wtforms",
        "yaml",
        "yarl",
        "zope",
        // ── Common test helpers ───────────────────────────────────────────────
        "mock",
        "factory",
    ];
    const JS_ROOTS: &[&str] = &[
        // ── Node.js built-in modules ──────────────────────────────────────────
        "fs",
        "path",
        "http",
        "https",
        "url",
        "util",
        "stream",
        "events",
        "crypto",
        "zlib",
        "buffer",
        "os",
        "process",
        "child_process",
        "worker_threads",
        "console",
        "assert",
        "querystring",
        "punycode",
        "readline",
        "net",
        "tls",
        "dns",
        "dgram",
        "cluster",
        "domain",
        "vm",
        "v8",
        "perf_hooks",
        "async_hooks",
        "inspector",
        "timers",
        "module",
        "repl",
        "string_decoder",
        // ── Popular npm packages ───────────────────────────────────────────────
        "react",
        "react-dom",
        "react-router",
        "react-router-dom",
        "next",
        "nuxt",
        "gatsby",
        "vue",
        "svelte",
        "angular",
        "lodash",
        "underscore",
        "ramda",
        "jest",
        "vitest",
        "mocha",
        "chai",
        "sinon",
        "jasmine",
        "karma",
        "testing-library",
        "supertest",
        "nock",
        "axios",
        "got",
        "node-fetch",
        "ky",
        "superagent",
        "express",
        "koa",
        "fastify",
        "hapi",
        "nestjs",
        "zod",
        "yup",
        "joi",
        "ajv",
        "rxjs",
        "mobx",
        "redux",
        "zustand",
        "jotai",
        "recoil",
        "immutable",
        "immer",
        "moment",
        "dayjs",
        "luxon",
        "date-fns",
        "class-validator",
        "class-transformer",
        "typeorm",
        "sequelize",
        "prisma",
        "knex",
        "mongoose",
        "graphql",
        "apollo",
        "relay",
        "socket.io",
        "ws",
        "webpack",
        "vite",
        "rollup",
        "esbuild",
        "parcel",
        "babel",
        "swc",
        "tsc",
        "eslint",
        "prettier",
        "stylelint",
        "tailwindcss",
        "styled-components",
        "emotion",
        "d3",
        "chart.js",
        "echarts",
        "three",
        "uuid",
        "nanoid",
        "cuid",
        "dotenv",
        "config",
        "convict",
        "sharp",
        "jimp",
        "nodemailer",
        "sendgrid",
        "aws-sdk",
        "firebase",
        "node",
    ];
    const RUST_ROOTS: &[&str] = &[
        "std",
        "core",
        "alloc",
        "proc_macro",
        "test",
        "serde",
        "serde_json",
        "serde_yaml",
        "tokio",
        "async_std",
        "futures",
        "anyhow",
        "thiserror",
        "miette",
        "clap",
        "structopt",
        "rayon",
        "crossbeam",
        "tracing",
        "log",
        "env_logger",
        "rusqlite",
        "sqlx",
        "diesel",
        "reqwest",
        "hyper",
        "axum",
        "actix",
        "warp",
        "rocket",
        "regex",
        "once_cell",
        "lazy_static",
        "rand",
        "uuid",
        "chrono",
        "time",
        "bytes",
        "http",
        "url",
        "itertools",
        "either",
        "parking_lot",
        "dashmap",
        "prost",
        "tonic",
        "nom",
        "pest",
        "combine",
        "criterion",
        "proptest",
        "quickcheck",
    ];

    /// Python built-in functions and types that never exist as indexed nodes.
    /// These are bare calls: `len(x)`, `str(x)`, `isinstance(x, T)` etc.
    const PYTHON_BUILTINS: &[&str] = &[
        // ── Core builtins ────────────────────────────────────────────────────
        "abs",
        "all",
        "any",
        "ascii",
        "bin",
        "bool",
        "breakpoint",
        "bytearray",
        "bytes",
        "callable",
        "chr",
        "classmethod",
        "compile",
        "complex",
        "delattr",
        "dict",
        "dir",
        "divmod",
        "enumerate",
        "eval",
        "exec",
        "filter",
        "float",
        "format",
        "frozenset",
        "getattr",
        "globals",
        "hasattr",
        "hash",
        "help",
        "hex",
        "id",
        "input",
        "int",
        "isinstance",
        "issubclass",
        "iter",
        "len",
        "list",
        "locals",
        "map",
        "max",
        "memoryview",
        "min",
        "next",
        "object",
        "oct",
        "open",
        "ord",
        "pow",
        "print",
        "property",
        "range",
        "repr",
        "reversed",
        "round",
        "set",
        "setattr",
        "slice",
        "sorted",
        "staticmethod",
        "str",
        "sum",
        "super",
        "tuple",
        "type",
        "vars",
        "zip",
        // ── Exceptions (bare raise / except patterns) ────────────────────────
        "Exception",
        "BaseException",
        "ValueError",
        "TypeError",
        "KeyError",
        "IndexError",
        "AttributeError",
        "ImportError",
        "RuntimeError",
        "StopIteration",
        "NotImplementedError",
        "PermissionError",
        "FileNotFoundError",
        "OSError",
        "IOError",
        "EnvironmentError",
        "ArithmeticError",
        "ZeroDivisionError",
        "OverflowError",
        "MemoryError",
        "RecursionError",
        "SystemExit",
        "KeyboardInterrupt",
        "GeneratorExit",
        "AssertionError",
        "BufferError",
        "EOFError",
        "ConnectionError",
        "TimeoutError",
        "UnicodeError",
        "UnicodeDecodeError",
        "UnicodeEncodeError",
        "LookupError",
        "NameError",
        "UnboundLocalError",
        "SyntaxError",
        "IndentationError",
        "TabError",
        "SystemError",
        "ReferenceError",
        "Warning",
        "UserWarning",
        "DeprecationWarning",
        "PendingDeprecationWarning",
        "RuntimeWarning",
        "FutureWarning",
        "UnicodeWarning",
        "BytesWarning",
        "ResourceWarning",
        // ── stdlib modules used as bare names ────────────────────────────────
        "os",
        "sys",
        "re",
        "json",
        "math",
        "time",
        "datetime",
        "date",
        "timedelta",
        "timezone",
        "pathlib",
        "subprocess",
        "logging",
        "collections",
        "functools",
        "itertools",
        "contextlib",
        "threading",
        "multiprocessing",
        "asyncio",
        "socket",
        "struct",
        "copy",
        "io",
        "abc",
        "warnings",
        "hashlib",
        "uuid",
        "tempfile",
        "shutil",
        "glob",
        "textwrap",
        "inspect",
        "traceback",
        "types",
        "string",
        "random",
        "queue",
        "ctypes",
        "platform",
        "statistics",
        "decimal",
        "Decimal",
        "fractions",
        "secrets",
        "weakref",
        "gc",
        "signal",
        "atexit",
        "unittest",
        "pytest",
        "dataclasses",
        "enum",
        "Enum",
        "IntEnum",
        "Flag",
        "StringIO",
        "BytesIO",
        "Path",
        "OrderedDict",
        "defaultdict",
        "Counter",
        "namedtuple",
        "deque",
        "chain",
        "partial",
        "wraps",
        "lru_cache",
        // ── Common test/mock names ────────────────────────────────────────────
        "patch",
        "Mock",
        "MagicMock",
        "AsyncMock",
        "sentinel",
        "call",
        "ANY",
        "mock",
        "mocker",
        "fixture",
        "parametrize",
        "mark",
        "raises",
        "warns",
        "skipIf",
        "skipUnless",
        "skip",
        "expectedFailure",
        // ── aiohttp / async / HA patterns ────────────────────────────────────
        "aiohttp",
        "aiofiles",
        "asyncio",
        "voluptuous",
        "attr",
        "attrs",
        // ── Common non-repo bare names ────────────────────────────────────────
        "u",
        "_",
        "__",
        "t",
        "e",
        "x",
        "n",
        "i",
        "k",
        "v",
        "s",
        "c",
        "d",
        "m",
        "r",
    ];
    const PYTHON_TEST_ASSERTIONS: &[&str] = &[
        "assertAlmostEqual",
        "assertAlmostEquals",
        "assertCountEqual",
        "assertDictEqual",
        "assertEqual",
        "assertEquals",
        "assertFalse",
        "assertGreater",
        "assertGreaterEqual",
        "assertIn",
        "assertIs",
        "assertIsInstance",
        "assertIsNone",
        "assertLess",
        "assertLessEqual",
        "assertListEqual",
        "assertLogs",
        "assertMultiLineEqual",
        "assertNotAlmostEqual",
        "assertNotEqual",
        "assertNotIn",
        "assertIsNot",
        "assertNotIsInstance",
        "assertIsNotNone",
        "assertNoLogs",
        "assertRaises",
        "assertRaisesMessage",
        "assertRaisesRegex",
        "assertRaisesRegexp",
        "assertRegex",
        "assertNotRegex",
        "assertSequenceEqual",
        "assertSetEqual",
        "assertTrue",
        "assertTupleEqual",
        "assertWarns",
        "assertWarnsRegex",
        "assertContains",
        "assertNotContains",
    ];

    /// True when `name` is a Python built-in function/type (bare, no dot).
    pub fn is_python_builtin(name: &str) -> bool {
        PYTHON_BUILTINS.contains(&name)
    }

    /// True for common unittest/Django TestCase assertions on `self`.
    pub fn is_python_test_assertion(raw_symbol: &str) -> bool {
        let Some((receiver, method)) = raw_symbol.split_once('.') else {
            return false;
        };
        let method = method
            .split(['.', ':', '/', ' '])
            .next()
            .unwrap_or("")
            .trim_end_matches("()");
        receiver == "self" && PYTHON_TEST_ASSERTIONS.contains(&method)
    }

    /// First path segment of a specifier (`a/b`, `a.b.c`, `a::b` alike).
    pub fn module_root(module_path: &str) -> &str {
        let trimmed = module_path
            .trim_start_matches("./")
            .trim_start_matches("../");
        // Scoped JS packages: `@org/pkg/…` → `pkg`.
        let unscoped = match trimmed.strip_prefix('@') {
            Some(rest) => match rest.split_once('/') {
                Some((_, pkg)) => pkg,
                None => rest,
            },
            None => trimmed,
        };
        unscoped.split(['/', '.', ':']).next().unwrap_or("")
    }

    /// True when the specifier's root names a known external package/stdlib.
    /// True when the specifier's root names a known external package/stdlib.
    /// A case-insensitive Python fallback recognizes capitalized class bases
    /// (`Enum`, `ABC`, `IO`) without listing every spelling.
    pub fn is_external_root(root: &str) -> bool {
        if PYTHON_ROOTS.contains(&root) || JS_ROOTS.contains(&root) || RUST_ROOTS.contains(&root) {
            return true;
        }
        let lowered = root.to_ascii_lowercase();
        PYTHON_ROOTS.iter().any(|candidate| *candidate == lowered)
    }

    /// Convenience predicate for a full specifier.
    pub fn is_external_module(module_path: &str) -> bool {
        is_external_root(module_root(module_path))
    }
}

/// Directory names never indexed or watched, regardless of gitignore state.
/// True when a repo-relative path belongs to the C family (.c/.h).
pub fn is_c_path(path: &str) -> bool {
    path.ends_with(".c") || path.ends_with(".h")
}

pub const IGNORED_DIR_NAMES: &[&str] = &[
    ".git",
    "__pycache__",
    ".venv",
    "venv",
    "node_modules",
    "target",
];

// ---------------------------------------------------------------------------
// File classification: skip reasons, binary detection, shebang routing
// ---------------------------------------------------------------------------

/// Reason a file was not fully indexed. Stored in `skipped_files.reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Binary,
    TooLarge,
    ParseError,
    UnsupportedExt,
    Ignored,
    Encoding,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::TooLarge => "too_large",
            Self::ParseError => "parse_error",
            Self::UnsupportedExt => "unsupported_ext",
            Self::Ignored => "ignored",
            Self::Encoding => "encoding",
        }
    }
}

/// Maximum file size to index (10 MB). Larger files are recorded as skipped.
pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;

/// Return true when the first 8 KB of a file contains a null byte (binary).
pub fn is_binary(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(8192)];
    probe.contains(&0u8)
}

/// Detect language from a shebang line (first line starting with `#!`).
/// Returns the `files.language` label or `None` if unrecognised.
pub fn shebang_language(bytes: &[u8]) -> Option<&'static str> {
    if !bytes.starts_with(b"#!") {
        return None;
    }
    let first_line = bytes.split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(first_line).ok()?;
    if line.contains("python") {
        return Some(LANGUAGE_PYTHON);
    }
    if line.contains("node") || line.contains("deno") {
        return Some(LANGUAGE_JAVASCRIPT);
    }
    if line.contains("bash") || line.contains("sh") {
        return Some("shell");
    }
    if line.contains("ruby") {
        return Some("ruby");
    }
    if line.contains("perl") {
        return Some("perl");
    }
    None
}

// ---------------------------------------------------------------------------
// Tier 2 / Tier 3 extension classification
// ---------------------------------------------------------------------------

/// Tier 2: text languages without a full grammar yet.
/// Files get a file node + FTS content indexing but no call-graph edges.
pub const TIER2_EXTENSIONS: &[(&str, &str)] = &[
    ("sh", "shell"),
    ("bash", "shell"),
    ("zsh", "shell"),
    ("rb", "ruby"),
    ("go", "go"),
    ("java", "java"),
    ("kt", "kotlin"),
    ("swift", "swift"),
    ("php", "php"),
    ("cs", "csharp"),
    ("cpp", "cpp"),
    ("cc", "cpp"),
    ("cxx", "cpp"),
    ("hpp", "cpp"),
    ("sql", "sql"),
    ("graphql", "graphql"),
    ("gql", "graphql"),
    ("proto", "protobuf"),
];

/// Tier 3: config / doc assets — file-level only, stored in asset_refs / FTS.
pub const TIER3_EXTENSIONS: &[(&str, &str)] = &[
    ("yaml", "yaml"),
    ("yml", "yaml"),
    ("json", "json"),
    ("jsonc", "json"),
    ("toml", "toml"),
    ("ini", "ini"),
    ("cfg", "ini"),
    ("conf", "ini"),
    ("env", "env"),
    ("envrc", "env"),
    ("md", "markdown"),
    ("mdx", "markdown"),
    ("rst", "markdown"),
    ("txt", "text"),
    ("dockerfile", "dockerfile"),
    ("makefile", "makefile"),
    ("mk", "makefile"),
    ("xml", "xml"),
    ("html", "html"),
    ("htm", "html"),
    ("css", "css"),
    ("scss", "css"),
    ("less", "css"),
    ("svg", "svg"),
];

/// The config tier language label (kept for compatibility).
pub const LANGUAGE_TEXT: &str = "text";

/// Return the tier-2 language label for an extension, if any.
pub fn tier2_language(ext: &str) -> Option<&'static str> {
    let ext_lc = ext.to_ascii_lowercase();
    TIER2_EXTENSIONS
        .iter()
        .find(|(e, _)| *e == ext_lc.as_str())
        .map(|(_, lang)| *lang)
}

/// Return the tier-3 language label for an extension, if any.
pub fn tier3_language(ext: &str) -> Option<&'static str> {
    let ext_lc = ext.to_ascii_lowercase();
    TIER3_EXTENSIONS
        .iter()
        .find(|(e, _)| *e == ext_lc.as_str())
        .map(|(_, lang)| *lang)
}

#[cfg(test)]
mod tests {
    #[test]
    fn external_roots_cover_requested_python_and_javascript_packages() {
        for root in [
            "pydantic",
            "sqlalchemy",
            "celery",
            "aiohttp",
            "httpx",
            "click",
            "flask",
            "fastapi",
            "numpy",
            "pandas",
            "attr",
            "aiofiles",
            "tailwindcss",
            "webpack",
            "vite",
            "esbuild",
            "express",
            "koa",
            "fastify",
            "graphql",
            "apollo",
        ] {
            assert!(super::external::is_external_root(root), "{root}");
        }
        assert!(!super::external::is_external_root("django"));
        assert!(!super::external::is_external_root("requests"));
    }
}
