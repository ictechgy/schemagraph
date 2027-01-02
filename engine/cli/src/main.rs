//! schemagraph CLI — scan으로 그래프를 만들고, 질의는 graph.json 위에서 한다.
//!
//! 종료 코드 계약:
//! - 0: 성공 (또는 보고할 것이 없음)
//! - 1: 질의가 발견을 보고함(--strict 시) 또는 대상을 못 찾음(notFound)
//! - 2: 사용법·엔진 오류 (잘못된 URL, 파일 없음, 파싱 불가)
//! - 64: `--format language-traversal`에서 해석하지 못한 subject가 있음 — notFound의 1
//!   대신 isthmus 계열 값을 쓰고, 문서는 출력된다
//! - 130: Ctrl+C로 질의·경로·검토 작업을 취소함

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use schemagraph_analysis::{self as analysis, Resolve};
use schemagraph_core::{Graph, Level};
use schemagraph_export::{self as export, GraphDoc};
use schemagraph_source::{self as source};
use serde::Deserialize;
use std::io::{BufReader, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

mod cache;
mod cancellation;
mod import;
mod mcp;
mod merge;
mod output;
mod policy;
mod review;

#[derive(Parser)]
#[command(
    name = "schemagraph",
    version,
    about = "Build a database dependency graph and inspect dependencies, evidence, and changes"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Attach offline dbt compiled SQL or observed queries to a catalog document.
    Import {
        catalog: PathBuf,
        #[arg(long, value_enum)]
        format: ImportFormat,
        #[arg(long)]
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long)]
        report: PathBuf,
        /// Root directory for validating dbt source and compiled SQL paths.
        #[arg(long)]
        project_root: Option<PathBuf>,
        #[arg(long, default_value_t = 67_108_864, value_parser = clap::value_parser!(u64).range(1..=536_870_912))]
        max_input_bytes: u64,
        #[arg(long, default_value_t = 100_000, value_parser = clap::value_parser!(u32).range(1..=1_000_000))]
        max_rows: u32,
        #[arg(long, default_value_t = 8_388_608, value_parser = clap::value_parser!(u64).range(1..=67_108_864))]
        max_sql_bytes: u64,
        #[arg(long, default_value_t = 67_108_864, value_parser = clap::value_parser!(u64).range(1..=536_870_912))]
        max_total_sql_bytes: u64,
    },
    /// Read a database catalog and write the dependency graph (the artifact).
    Scan {
        /// Connection URL: sqlite:PATH, postgres://…, mysql://… — omit with --document.
        url: Option<String>,
        /// Output path for graph.json ('-' for stdout).
        #[arg(short, long, default_value = "graph.json")]
        output: String,
        /// Also dump the raw catalog document to this path (debugging / fixtures).
        #[arg(long)]
        emit_document: Option<PathBuf>,
        /// Wire version for --emit-document; v1 remains the compatibility default.
        #[arg(long, requires = "emit_document", value_parser = clap::value_parser!(u32).range(1..=2))]
        document_version: Option<u32>,
        /// Build the graph from a catalog document (probe output) instead of a live URL.
        #[arg(long)]
        document: Option<PathBuf>,
        /// Add name-heuristic `inferred` edges (opt-in — never a dependency basis).
        #[arg(long)]
        inferred: bool,
        /// Logical source label for comparing snapshots; never a connection URL.
        #[arg(long)]
        source_id: Option<String>,
        /// Restrict the collected document to these schemas.
        #[arg(long, value_delimiter = ',')]
        schema: Vec<String>,
        /// Also collect native DB dependency catalog facts when supported.
        #[arg(long)]
        catalog_dependencies: bool,
        /// Add declared application SQL uses from a directory of .sql files.
        #[arg(long)]
        sql_dir: Option<PathBuf>,
        /// Default schema for application SQL (required when several are collected).
        #[arg(long, requires = "sql_dir")]
        query_schema: Option<String>,
        /// Reuse SQL body analysis from this trusted, private directory (catalog and usage
        /// stay fresh). Keep it outside checked-out code; a symlinked, foreign-owned, or
        /// group/other-writable directory disables the cache with a warning. Entries are
        /// authenticated with SCHEMAGRAPH_CACHE_KEY or a per-user key file
        /// (${XDG_CONFIG_HOME:-$HOME/.config}/schemagraph/cache.key).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
    },
    /// Render the graph as Mermaid, JSON, DOT, or offline HTML.
    Graph {
        /// Input graph.json produced by `scan`.
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        #[arg(long, value_enum, default_value_t = GraphFormat::Json)]
        format: GraphFormat,
        /// Aggregation level (column = member level).
        #[arg(long, value_enum)]
        level: Option<LevelArg>,
    },
    /// Find vertices by name substring or `*`/`?` glob (case-insensitive).
    Search {
        /// Substring of an id or name, or a glob over the whole id.
        pattern: String,
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        /// Restrict matches to one vertex kind (for example table, view, column).
        #[arg(long)]
        kind: Option<String>,
        /// `names` lists ids; `summary` adds kind, schema, name, and neighbor counts.
        #[arg(long, value_enum, default_value_t = DetailArg::Names)]
        detail: DetailArg,
        /// Max matches before `truncated` is reported.
        #[arg(long, default_value_t = 100)]
        max: usize,
    },
    /// Who depends on this object / what does it depend on (agent JSON).
    Query {
        /// Object name or qualified id (schema.object[.member]); several only with
        /// --format language-traversal.
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        #[arg(long, default_value_t = 1)]
        depth: u32,
        /// Max neighbors per direction before `truncated` is reported. With
        /// --format language-traversal: max entries in the combined `reached` list
        /// across all subjects, keeping the nearest (depth, then id).
        #[arg(long, default_value_t = 256)]
        max: usize,
        /// Max vertices visited by each directional traversal.
        #[arg(long, default_value_t = 100_000)]
        max_visited: usize,
        /// Max dependency edges examined by each directional traversal.
        #[arg(long, default_value_t = 1_000_000)]
        max_examined_edges: usize,
        /// Traversal direction; required with --format language-traversal, which
        /// reports one direction.
        #[arg(long, value_enum)]
        direction: Option<DirectionArg>,
        #[command(flatten)]
        report: ReportArgs,
    },
    /// What breaks if this object is changed or dropped (reverse transitive closure).
    Impact {
        /// Object name or qualified id (schema.object[.member]); several only with
        /// --format language-traversal.
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        /// Max impacted objects before `truncated` is reported. With
        /// --format language-traversal: max entries in the combined `reached` list
        /// across all subjects, keeping the nearest (depth, then id).
        #[arg(long, default_value_t = 1024)]
        max: usize,
        /// Max vertices visited by the reverse traversal.
        #[arg(long, default_value_t = 100_000)]
        max_visited: usize,
        /// Max dependency edges examined by the reverse traversal.
        #[arg(long, default_value_t = 1_000_000)]
        max_examined_edges: usize,
        #[command(flatten)]
        report: ReportArgs,
    },
    /// Dead-object candidates: consumers nothing in the database references.
    Dead {
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        /// Max candidates before `truncated` is reported.
        #[arg(long, default_value_t = 1024)]
        max: usize,
        /// Exit 1 when any candidate is reported (for CI).
        #[arg(long)]
        strict: bool,
        /// Optional TOML policy; schemagraph.toml is loaded when present.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Preserve matching entry points and their transitive dependencies.
        #[arg(long, value_delimiter = ',')]
        retain: Vec<String>,
        /// Reproducible date used to evaluate expiring suppressions.
        #[arg(long)]
        as_of: Option<String>,
    },
    /// Report tables and indexes with no observed reads in their statistics window.
    Unused {
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        /// Max candidates before `truncated` is reported.
        #[arg(long, default_value_t = 1024)]
        max: usize,
        /// Exit 1 when any candidate is reported (for CI).
        #[arg(long)]
        strict: bool,
    },
    /// Report structured per-object analysis coverage and diagnostic codes.
    Diagnostics {
        name: Option<String>,
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
    },
    /// Explain incident edges using their catalog or SQL provenance.
    Explain {
        name: String,
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        #[arg(long, default_value_t = 1024)]
        max: usize,
    },
    /// Find shortest dependency paths (use --reverse for impact direction).
    Path {
        from: String,
        to: String,
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        #[arg(long, default_value_t = 32)]
        max_paths: usize,
        #[arg(long, default_value_t = 32)]
        depth: u32,
        #[arg(long, default_value_t = 100_000)]
        max_visited: usize,
        #[arg(long, default_value_t = 1_000_000)]
        max_edges: usize,
        #[arg(long)]
        reverse: bool,
    },
    /// Report dependency cycles (delete ordering / deadlock analysis).
    Cycles {
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        #[arg(long, value_enum, default_value_t = LevelArg::Object)]
        level: LevelArg,
        /// Exit 1 when cycles are found (CI gate).
        #[arg(long)]
        strict: bool,
    },
    /// Report collected usage statistics (evidence, not a deletion verdict).
    Stats {
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
    },
    /// Compare two snapshots — graph.json↔graph.json or document↔document.
    Diff {
        /// Older snapshot (graph.json or catalog document).
        old: PathBuf,
        /// Newer snapshot (same artifact kind as old).
        new: PathBuf,
        /// Exit 1 when any difference is found (CI drift gate).
        #[arg(long)]
        strict: bool,
    },
    /// Review catalog changes and trace their dependents in the previous snapshot.
    Review {
        before: PathBuf,
        after: PathBuf,
        #[arg(long)]
        strict: bool,
        #[arg(long)]
        require_complete: bool,
        /// Apply a versioned review policy without changing graph facts.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Mark previously reviewed finding fingerprints as existing.
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Evaluate expiring waivers at this explicit YYYY-MM-DD date.
        #[arg(long)]
        as_of: Option<String>,
        /// Write a baseline only for a complete, comparable review.
        #[arg(long)]
        write_baseline: Option<PathBuf>,
        #[arg(long, default_value_t = 256)]
        max_changes: usize,
        #[arg(long, default_value_t = 1024)]
        max_impacted: usize,
        /// Maximum vertices per changed object's impact traversal.
        #[arg(long, default_value_t = 100_000)]
        max_visited: usize,
        /// Maximum examined edges per changed object's impact traversal.
        #[arg(long, default_value_t = 1_000_000)]
        max_examined_edges: usize,
        #[arg(long,value_enum,default_value_t=ReviewFormat::Json)]
        format: ReviewFormat,
    },
    /// Serve read-only MCP tools over one preloaded graph (stdio JSON-RPC; v1 standard alias: `mcp`).
    #[command(visible_alias = "mcp")]
    Serve {
        #[arg(
            short,
            long,
            visible_alias = "graph-file",
            default_value = "graph.json"
        )]
        graph: PathBuf,
        /// Retention policy for the `dead` tool; schemagraph.toml is not read implicitly.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Retention roots for the `dead` tool, as with `dead --retain`.
        #[arg(long, value_delimiter = ',')]
        retain: Vec<String>,
        /// Date for expiring suppressions, as with `dead --as-of`.
        #[arg(long)]
        as_of: Option<String>,
    },
    /// Merge catalog documents under their explicit source-id namespaces.
    Merge {
        #[arg(required = true, num_args = 2..)]
        documents: Vec<PathBuf>,
        #[arg(short, long, default_value = "graph.json")]
        output: String,
    },
    /// Export column lineage as OpenLineage RunEvents (NDJSON, one event per SQL body).
    Openlineage {
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        /// Job and dataset namespace, for example postgres://db.example:5432. In a merged
        /// graph it is the job namespace and the dataset namespace of every source without
        /// --source-namespace.
        #[arg(long)]
        namespace: String,
        /// Database name prefixed to dataset and job names (database.schema.object). Single
        /// graphs only; a merged graph prefixes each source's datasets with --source-database
        /// or the source id.
        #[arg(long)]
        database: Option<String>,
        /// Merged graphs: dataset namespace for one source, as SRC=URI (repeatable).
        #[arg(long = "source-namespace", value_name = "SRC=URI")]
        source_namespaces: Vec<String>,
        /// Merged graphs: database name in one source's dataset names, as SRC=NAME
        /// (repeatable); defaults to the source id.
        #[arg(long = "source-database", value_name = "SRC=NAME")]
        source_databases: Vec<String>,
        /// RFC 3339 event time; defaults to now. Fix it for reproducible output.
        #[arg(long)]
        event_time: Option<String>,
        /// Output path; '-' or omitted writes to stdout.
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Export catalog declarations as isthmus bridge-facts (persistence target).
    Facts {
        /// Catalog document to convert (probe output or scan --emit-document).
        #[arg(long)]
        document: PathBuf,
        /// Project root shared with code-side producer documents (the join key).
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Output path; '-' or omitted writes to stdout.
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Report schema facts and unresolved SQL references from the graph.
    Lint {
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        #[arg(long, default_value_t = 256)]
        max: usize,
        /// Exit 1 for confirmed non-advisory findings, or 2 when coverage is incomplete.
        #[arg(long)]
        strict: bool,
    },
    /// Print the agent skill document for consuming this tool's output.
    Skill,
    /// Describe catalog versions and features so producers can choose a compatible format.
    DocumentCapabilities,
    /// Check declared dependency rules against the graph (CI gate).
    Rules {
        #[arg(short, long, default_value = "graph.json")]
        graph: PathBuf,
        /// Rules file (TOML). Each [[rule]] declares name/from/to(/kinds).
        #[arg(short, long, default_value = "schemagraph.toml")]
        config: PathBuf,
        /// Exit 1 when any rule is violated.
        #[arg(long)]
        strict: bool,
        /// Check the graph projected to this level, so one object dependency is one
        /// violation instead of one per column edge (default: every recorded edge).
        #[arg(long, value_enum)]
        level: Option<RulesLevelArg>,
    },
}

/// `rules --level`이 받는 레벨. 멤버 레벨 투영은 객체 간선을 지우므로 받지 않는다.
#[derive(Clone, Copy, ValueEnum)]
enum RulesLevelArg {
    Schema,
    Object,
}

impl RulesLevelArg {
    fn level(self) -> Level {
        match self {
            RulesLevelArg::Schema => Level::Schema,
            RulesLevelArg::Object => Level::Object,
        }
    }
}

/// `query`·`impact`의 출력 형식과 `language-traversal` 머리 값.
///
/// 머리 값(project·revision·generatedAt)은 language-traversal 문서에만 실린다. 기본
/// JSON에 주면 조용히 버려지는 대신 오류로 알린다 — 사용자는 값이 실렸다고 믿는다.
#[derive(clap::Args)]
struct ReportArgs {
    /// Output format: the command's own JSON, or an isthmus language-traversal
    /// document (accepts several subjects).
    #[arg(long, value_enum, default_value_t = ReportFormat::Json)]
    format: ReportFormat,
    /// Project root recorded in language-traversal output (canonicalized like
    /// `facts --project`; default: current directory).
    #[arg(long)]
    project: Option<PathBuf>,
    /// Source revision recorded as `revision` in language-traversal output
    /// (for example a git commit).
    #[arg(long)]
    revision: Option<String>,
    /// RFC 3339 `generatedAt` for language-traversal output; defaults to now.
    /// Fix it for reproducible output.
    #[arg(long)]
    generated_at: Option<String>,
}

/// `query`·`impact`의 `--format` 값. 변형의 문서 주석은 `--help`에 그대로 보이므로
/// 사용자 출력 규칙에 따라 영어로 쓴다.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReportFormat {
    /// The command's own JSON (schemagraph-query or schemagraph-impact).
    Json,
    /// isthmus language-traversal v1 document.
    LanguageTraversal,
    /// Compact text for `impact` only: one object per line, at most 20 lines.
    Agent,
}

/// `query --direction`의 CLI 값 — 와이어 라벨은 export가 소유한다.
#[derive(Clone, Copy, ValueEnum)]
enum DirectionArg {
    /// What the subjects depend on (outgoing edges).
    Dependencies,
    /// What depends on the subjects (incoming edges).
    Dependents,
}

impl DirectionArg {
    /// export의 방향으로 바꾼다.
    fn direction(self) -> export::language_traversal::Direction {
        match self {
            Self::Dependencies => export::language_traversal::Direction::Dependencies,
            Self::Dependents => export::language_traversal::Direction::Dependents,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum GraphFormat {
    Mermaid,
    Json,
    Dot,
    Html,
}

/// `search --detail`의 CLI 값 — 와이어 라벨은 export가 소유한다.
#[derive(Clone, Copy, ValueEnum)]
enum DetailArg {
    Names,
    Summary,
}

impl DetailArg {
    /// export의 공개 단계로 바꾼다.
    fn detail(self) -> export::search::SearchDetail {
        match self {
            Self::Names => export::search::SearchDetail::Names,
            Self::Summary => export::search::SearchDetail::Summary,
        }
    }
}

/// MCP가 CLI `--level`과 같은 라벨·같은 대응으로 레벨을 해석하게 한다.
pub(crate) fn parse_level_label(label: &str) -> Option<Level> {
    LevelArg::from_str(label, false).ok().map(|arg| arg.level())
}

#[derive(Clone, ValueEnum)]
enum ReviewFormat {
    Json,
    Markdown,
    Sarif,
    /// Compact text: one changed object per line, at most 20 lines.
    Agent,
}

#[derive(Clone, Copy, ValueEnum)]
enum ImportFormat {
    Dbt,
    QueryLog,
}

#[derive(Clone, ValueEnum)]
enum LevelArg {
    Schema,
    Object,
    /// Member level; columns are the members that carry dependencies.
    Column,
    Member,
}

impl LevelArg {
    fn level(&self) -> Level {
        match self {
            LevelArg::Schema => Level::Schema,
            LevelArg::Object => Level::Object,
            LevelArg::Column | LevelArg::Member => Level::Member,
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let code = match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            2
        }
    };
    std::process::exit(cancellation::exit_code(code));
}

async fn run(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::Import {
            catalog,
            format,
            input,
            output,
            report,
            project_root,
            max_input_bytes,
            max_rows,
            max_sql_bytes,
            max_total_sql_bytes,
        } => {
            let kind = match format {
                ImportFormat::Dbt => source::imports::ImportKind::DbtManifest,
                ImportFormat::QueryLog => source::imports::ImportKind::QueryLogJsonl,
            };
            import::run(
                &catalog,
                &input,
                &output,
                &report,
                kind,
                project_root.as_deref(),
                source::codec::LATEST_DOCUMENT_VERSION,
                source::imports::ImportLimits {
                    max_input_bytes,
                    max_rows: max_rows as usize,
                    max_sql_bytes,
                    max_total_sql_bytes,
                    ..Default::default()
                },
            )
        }
        Command::Scan {
            url,
            output,
            emit_document,
            document_version,
            document,
            inferred,
            source_id,
            schema,
            catalog_dependencies,
            sql_dir,
            query_schema,
            cache_dir,
        } => {
            scan(
                url.as_deref(),
                document.as_deref(),
                &output,
                emit_document.as_deref(),
                document_version.unwrap_or(if sql_dir.is_some() { 2 } else { 1 }),
                inferred,
                source_id.as_deref(),
                &schema,
                catalog_dependencies,
                sql_dir.as_deref(),
                query_schema.as_deref(),
                cache_dir.as_deref(),
            )
            .await
        }
        Command::Graph {
            graph,
            format,
            level,
        } => render_graph(&graph, format, level.map(|level| level.level())),
        Command::Search {
            pattern,
            graph,
            kind,
            detail,
            max,
        } => search(&pattern, &graph, kind.as_deref(), detail.detail(), max),
        Command::Query {
            names,
            graph,
            depth,
            max,
            max_visited,
            max_examined_edges,
            direction,
            report,
        } => {
            let budget = analysis::budget::Budget {
                max_visited,
                max_examined_edges,
            };
            match report.format {
                ReportFormat::Json => {
                    let name = single_subject("query JSON", &names, &report)?;
                    if direction.is_some() {
                        bail!("--direction applies only to --format language-traversal; the default query JSON reports both directions");
                    }
                    query(name, &graph, depth, max, max_visited, max_examined_edges)
                }
                ReportFormat::Agent => {
                    bail!("--format agent applies only to impact and review; use impact <name> --format agent, or drop --format for query JSON")
                }
                ReportFormat::LanguageTraversal => {
                    let direction = direction.ok_or_else(|| {
                        anyhow!("--format language-traversal reports one direction; pass --direction dependencies or --direction dependents")
                    })?;
                    let request = TraversalRequest {
                        names: &names,
                        graph: &graph,
                        direction: direction.direction(),
                        depth,
                        max,
                        budget,
                    };
                    language_traversal(&request, &report)
                }
            }
        }
        Command::Impact {
            names,
            graph,
            max,
            max_visited,
            max_examined_edges,
            report,
        } => match report.format {
            ReportFormat::Json | ReportFormat::Agent => {
                let agent = report.format == ReportFormat::Agent;
                let output = if agent {
                    "impact agent output"
                } else {
                    "impact JSON"
                };
                let name = single_subject(output, &names, &report)?;
                let budget = analysis::budget::Budget {
                    max_visited,
                    max_examined_edges,
                };
                impact(name, &graph, max, budget, agent)
            }
            ReportFormat::LanguageTraversal => {
                let request = TraversalRequest {
                    names: &names,
                    graph: &graph,
                    direction: export::language_traversal::Direction::Dependents,
                    depth: u32::MAX,
                    max,
                    budget: analysis::budget::Budget {
                        max_visited,
                        max_examined_edges,
                    },
                };
                language_traversal(&request, &report)
            }
        },
        Command::Dead {
            graph,
            max,
            strict,
            config,
            retain,
            as_of,
        } => {
            let policy = policy::load(config.as_deref(), &retain, as_of.as_deref())?;
            dead(&graph, max, strict, &policy)
        }
        Command::Unused { graph, max, strict } => unused(&graph, max, strict),
        Command::Diagnostics { graph, name } => diagnostics(&graph, name.as_deref()),
        Command::Explain { graph, name, max } => explain(&graph, &name, max),
        Command::Path {
            graph,
            from,
            to,
            max_paths,
            depth,
            max_visited,
            max_edges,
            reverse,
        } => path_report(
            &graph,
            &from,
            &to,
            analysis::paths::SearchOptions {
                max_paths,
                max_depth: depth,
                max_visited,
                max_edges,
                reverse,
            },
        ),
        Command::Cycles {
            graph,
            level,
            strict,
        } => cycles(&graph, level.level(), strict),
        Command::Stats { graph } => stats(&graph),
        Command::Diff { old, new, strict } => diff(&old, &new, strict),
        Command::Review {
            before,
            after,
            strict,
            require_complete,
            policy,
            baseline,
            as_of,
            write_baseline,
            max_changes,
            max_impacted,
            max_visited,
            max_examined_edges,
            format,
        } => review::run_with_options(review::ReviewOptions {
            before: &before,
            after: &after,
            strict,
            require_complete,
            max_changes,
            max_impacted,
            budget: analysis::budget::Budget {
                max_visited,
                max_examined_edges,
            },
            format: match format {
                ReviewFormat::Json => review::ReviewOutputFormat::Json,
                ReviewFormat::Markdown => review::ReviewOutputFormat::Markdown,
                ReviewFormat::Sarif => review::ReviewOutputFormat::Sarif,
                ReviewFormat::Agent => review::ReviewOutputFormat::Agent,
            },
            policy: policy.as_deref(),
            baseline: baseline.as_deref(),
            as_of: as_of.as_deref(),
            write_baseline: write_baseline.as_deref(),
        }),
        Command::Serve {
            graph,
            config,
            retain,
            as_of,
        } => {
            // 정책은 운영자가 시작 시 명시한다 — 도구 인자나 실행 위치의 파일에 좌우되지 않는다.
            let retention = policy::load_explicit(config.as_deref(), &retain, as_of.as_deref())?;
            let graph = load_graph(&graph)?;
            let snapshot = mcp::Snapshot {
                graph: &graph,
                retention: &retention,
            };
            mcp::serve(
                &snapshot,
                BufReader::new(std::io::stdin()),
                std::io::stdout(),
            )?;
            Ok(0)
        }
        Command::Merge { documents, output } => {
            output::validate_paths(
                &documents.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
                &output::file_path(Some(&output))
                    .into_iter()
                    .collect::<Vec<_>>(),
            )?;
            write_graph_output(&output, &merge::run(&documents)?)?;
            Ok(0)
        }
        Command::Facts {
            document,
            project,
            output,
        } => facts(&document, &project, output.as_deref()),
        Command::Openlineage {
            graph,
            namespace,
            database,
            source_namespaces,
            source_databases,
            event_time,
            output,
        } => openlineage(
            &graph,
            LineageNames {
                namespace: &namespace,
                database: database.as_deref(),
                source_namespaces: &source_namespaces,
                source_databases: &source_databases,
            },
            event_time.as_deref(),
            output.as_deref(),
        ),
        Command::Lint { graph, max, strict } => {
            let graph = load_graph(&graph)?;
            let report = analysis::schema_lint::lint(&graph, max);
            println!(
                "{}",
                serde_json::to_string_pretty(&export::lint::to_value(&report))?
            );
            Ok(if strict && !report.complete {
                2
            } else if strict && report.blocking_count > 0 {
                1
            } else {
                0
            })
        }
        Command::Skill => {
            // 패키지 밖의 파일은 cargo install에서 사라지므로 사본을 포함한다.
            // 원본 skills/schemagraph/SKILL.md를 고치면 cli/SKILL.md도 갱신한다.
            print!("{}", include_str!("../SKILL.md"));
            Ok(0)
        }
        Command::DocumentCapabilities => {
            let value = serde_json::json!({
                "defaultVersion": source::document::DOCUMENT_VERSION,
                "supportedVersions": [1, source::codec::LATEST_DOCUMENT_VERSION],
                "supportedFeatures": source::codec::SUPPORTED_FEATURES,
                "formats": ["json", "ndjson"],
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(0)
        }
        Command::Rules {
            graph,
            config,
            strict,
            level,
        } => rules(&graph, &config, strict, level.map(|level| level.level())),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "scan 명령의 검증된 CLI 옵션들을 수집 경계로 전달한다"
)]
async fn scan(
    url: Option<&str>,
    document: Option<&std::path::Path>,
    output: &str,
    emit_document: Option<&std::path::Path>,
    document_version: u32,
    inferred: bool,
    source_id: Option<&str>,
    schemas: &[String],
    catalog_dependencies: bool,
    sql_dir: Option<&std::path::Path>,
    query_schema: Option<&str>,
    cache_dir: Option<&std::path::Path>,
) -> Result<i32> {
    let graph_output = output::file_path(Some(output));
    let database_input = url.map(source::local_database_path).transpose()?.flatten();
    let sql_files = sql_dir
        .map(source::sql_files::collect)
        .transpose()
        .map_err(|error| anyhow!(error))?;
    output::validate_paths(
        &document
            .into_iter()
            .chain(database_input.as_deref())
            .chain(
                sql_files
                    .iter()
                    .flat_map(source::sql_files::SqlFiles::paths),
            )
            .collect::<Vec<_>>(),
        &graph_output
            .into_iter()
            .chain(emit_document)
            .collect::<Vec<_>>(),
    )?;
    if let Some(id) = source_id {
        source::context::validate_source_id(id).map_err(|e| anyhow!(e))?;
    }
    let mut doc = match (url, document) {
        (Some(url), None) => if catalog_dependencies {
            source::read_with_dependencies(url).await
        } else {
            source::read(url).await
        }
        .context("database scan failed; check the connection settings and catalog permissions")?,
        (None, Some(path)) => load_document(path)?,
        (None, None) => bail!("either a URL or --document is required"),
        (Some(_), Some(_)) => bail!("a URL and --document cannot be used together; pass only one"),
    };
    source::context::annotate(&mut doc, source_id, schemas).map_err(|e| anyhow!(e))?;
    if let Some(files) = &sql_files {
        let schema = match query_schema {
            Some(schema) => schema.to_owned(),
            None if doc.schemas.len() == 1 => doc.schemas[0].name.clone(),
            None => {
                bail!("--query-schema is required when the catalog contains multiple or no schemas")
            }
        };
        source::sql_files::attach_collected(&mut doc, files, &schema).map_err(|e| anyhow!(e))?;
    }
    let staged_document = if let Some(path) = emit_document {
        let value = source::codec::document_to_value(&doc, document_version)
            .map_err(|error| anyhow!(error))?;
        Some(output::StagedOutput::new(path, |writer| {
            serde_json::to_writer_pretty(&mut *writer, &value)?;
            writer.write_all(b"\n")?;
            Ok(())
        })?)
    } else {
        None
    };
    let mut cache = cache_dir
        .map(|directory| cache::DiskBodyCache::new(directory, &doc))
        .transpose()
        .context("could not prepare SQL analysis cache; check directory permissions")?;
    let graph = analyze_document_with_cache(
        &doc,
        inferred,
        cache
            .as_mut()
            .map(|cache| cache as &mut (dyn schemagraph_parser::BodyCache + Send)),
    );
    if let Some(cache) = &cache {
        let stats = cache.stats();
        eprintln!(
            "schemagraph cache: hits={} misses={} writes={} warnings={}",
            stats.hits, stats.misses, stats.writes, stats.warnings
        );
    }
    // 그래프는 원문을 소유하지 않으므로 출력 전에 큰 카탈로그를 해제한다.
    drop(doc);
    // 두 파일 모두 직렬화한 뒤 공개한다. rename 두 번이 하나의 트랜잭션은 아니다.
    let staged_graph = graph_output
        .map(|path| output::StagedOutput::new(path, |writer| write_graph(writer, &graph)))
        .transpose()?;
    if let Some(document) = staged_document {
        document.publish()?;
    }
    match staged_graph {
        Some(graph) => graph.publish()?,
        None => write_graph_output(output, &graph)?,
    }
    Ok(0)
}

fn analyze_document(doc: &source::CatalogDocument, inferred: bool) -> Graph {
    analyze_document_with_cache(doc, inferred, None)
}

/// SQL 몸체 분석 스레드의 스택 예약 크기.
///
/// sqlparser는 집합·이항 연산 사슬을 반복문으로 왼쪽 깊은 트리로 만들고, 그 트리를
/// 방문·비교·복제·해제하는 코드는 재귀라 사슬 길이만큼 스택을 쓴다. parser가 문장별
/// 사슬 연산자 수에 상한을 두므로 상한까지의 입력이 쓰는 스택도 정해진다. release
/// (aarch64)에서 두 상한을 한 문장의 WINDOW 정의에 채운 입력이 166MiB로 가장 많이
/// 썼고, 프레임 크기가 다른 대상을 감안해 3배쯤 여유를 둔다. 메인 스레드 스택은
/// 플랫폼과 ulimit마다 달라 같은 입력이 어디서는 abort가 되므로 크기를 고정한다.
/// 운영체제는 실제로 닿은 페이지만 메모리로 잡는다.
const ANALYSIS_STACK_BYTES: usize = 512 * 1024 * 1024;

fn analyze_document_with_cache(
    doc: &source::CatalogDocument,
    inferred: bool,
    cache: Option<&mut (dyn schemagraph_parser::BodyCache + Send)>,
) -> Graph {
    let mut work = Some(move || {
        analyze_on_current_thread(
            doc,
            inferred,
            cache.map(|cache| cache as &mut dyn schemagraph_parser::BodyCache),
        )
    });
    let spawned = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("sql-analysis".into())
            .stack_size(ANALYSIS_STACK_BYTES)
            .spawn_scoped(scope, || work.take().map(|analyze| analyze()))
            .map(|worker| worker.join())
    });
    match spawned {
        // 분석 중 panic은 메인 스레드에서 그대로 다시 일으켜 종료 코드를 바꾸지 않는다.
        Ok(joined) => joined
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            .expect("the analysis worker runs the work it was given exactly once"),
        Err(error) => {
            eprintln!(
                "warning: could not reserve a {} MiB SQL analysis stack ({error}); analyzing on the main thread, so extremely long SQL operator chains may abort",
                ANALYSIS_STACK_BYTES >> 20
            );
            // 스레드를 만들지 못했으면 클로저가 실행되지 않았으므로 아직 남아 있다.
            let analyze = work
                .take()
                .expect("unspawned analysis work is still pending");
            analyze()
        }
    }
}

/// 문서의 그래프를 만들고 몸체를 파싱해 간선과 한계를 싣는다.
fn analyze_on_current_thread(
    doc: &source::CatalogDocument,
    inferred: bool,
    cache: Option<&mut dyn schemagraph_parser::BodyCache>,
) -> Graph {
    let mut graph = source::graph::document_to_graph(doc);
    // 몸체 파싱은 엔진의 일 — reader는 원문만 옮기고 의미는 여기서 해석한다.
    let (_enriched, notes) = schemagraph_parser::enrich_with_cache(&mut graph, doc, cache);
    for note in notes {
        graph.add_limitation(note);
    }
    if inferred {
        // 이름 규칙 추정은 opt-in — 카탈로그·몸체 증거와 섞이지 않게
        // 별도 패스로 돌리고 한계도 그대로 limitations에 싣는다.
        let (_n, inotes) = schemagraph_parser::enrich_inferred(&mut graph, doc);
        for note in inotes {
            graph.add_limitation(note);
        }
    }
    graph
}

/// 카탈로그 문서를 isthmus bridge-facts 문서로 변환해 출력한다.
/// `project`는 호출 측 문서와 공유하는 realpath라 canonicalize로 정규화한다
/// — 다른 표기의 같은 경로가 조인에서 갈라지지 않게 한다.
fn facts(document: &Path, project: &Path, output: Option<&str>) -> Result<i32> {
    output::validate_paths(
        &[document],
        &output::file_path(output).into_iter().collect::<Vec<_>>(),
    )?;
    let doc = load_document(document)?;
    let project = std::fs::canonicalize(project).with_context(|| {
        format!(
            "cannot read project root: {}; pass an existing directory",
            project.display()
        )
    })?;
    let generated_at = rfc3339_utc_now()?;
    let value = source::bridge_facts::bridge_facts_document(
        &doc,
        project.to_string_lossy().as_ref(),
        env!("CARGO_PKG_VERSION"),
        &generated_at,
    );
    source::bridge_facts::check_fact_limit(&value).map_err(|error| anyhow!(error))?;
    let json = export::to_pretty_json(&value)?;
    match output {
        Some(path) if path != "-" => {
            output::atomic_write(Path::new(path), |writer| {
                writeln!(writer, "{json}")?;
                Ok(())
            })?;
        }
        _ => println!("{json}"),
    }
    Ok(0)
}

/// `openlineage`의 이름 옵션 — 전역 namespace·데이터베이스와 합친 그래프의 source별 자리.
struct LineageNames<'a> {
    namespace: &'a str,
    database: Option<&'a str>,
    source_namespaces: &'a [String],
    source_databases: &'a [String],
}

/// 그래프 계보를 OpenLineage RunEvent NDJSON으로 쓴다.
///
/// 이벤트 시각을 고정하면 같은 그래프는 같은 파일이 된다(runId는 내용에서 만든다).
fn openlineage(
    path: &Path,
    names: LineageNames<'_>,
    event_time: Option<&str>,
    output: Option<&str>,
) -> Result<i32> {
    output::validate_paths(
        &[path],
        &output::file_path(output).into_iter().collect::<Vec<_>>(),
    )?;
    if names.namespace.trim().is_empty() {
        bail!(
            "--namespace must be nonempty; use the data source URI, such as postgres://host:5432"
        );
    }
    let event_time = match event_time {
        Some(time) => validate_rfc3339(time)?.to_owned(),
        None => rfc3339_utc_now()?,
    };
    let graph = load_graph(path)?;
    let sources = lineage_sources(&graph, &names)?;
    let result = lineage_events(&graph, &names, sources, &event_time)?;
    write_ndjson(&result.events, output)?;
    report_lineage_gaps(&graph, &result);
    Ok(0)
}

/// 합친 그래프면 source마다 데이터셋 이름 자리를 정한다. 단일 그래프면 빈 맵이다.
///
/// 정점의 스키마·객체 이름은 source 안의 로컬 이름이라, source마다 데이터베이스 자리(기본은
/// source id)를 따로 둬야 같은 이름의 테이블이 한 데이터셋으로 합쳐지지 않는다. namespace는
/// `--source-namespace`가 없으면 전역 `--namespace`다.
fn lineage_sources(
    graph: &Graph,
    names: &LineageNames<'_>,
) -> Result<std::collections::BTreeMap<String, export::openlineage::SourceNaming>> {
    let Some(sources) = schemagraph_core::merged_sources(graph) else {
        for (flag, values) in [
            ("--source-namespace", names.source_namespaces),
            ("--source-database", names.source_databases),
        ] {
            if !values.is_empty() {
                bail!("{flag} applies to merged graphs; this graph has no source namespaces, so use --namespace and --database");
            }
        }
        return Ok(std::collections::BTreeMap::new());
    };
    if names.database.is_some() {
        bail!(
            "--database names a single source, but this is a merged graph; each source's datasets use its source id as the database name, or set one with --source-database SRC=NAME"
        );
    }
    let namespaces = source_assignments("--source-namespace", names.source_namespaces, &sources)?;
    let databases = source_assignments("--source-database", names.source_databases, &sources)?;
    Ok(sources
        .iter()
        .map(|source| {
            let naming = export::openlineage::SourceNaming {
                namespace: namespaces
                    .get(*source)
                    .map_or(names.namespace, String::as_str)
                    .to_owned(),
                database: databases
                    .get(*source)
                    .map_or(*source, String::as_str)
                    .to_owned(),
            };
            ((*source).to_owned(), naming)
        })
        .collect())
}

/// `SRC=VALUE` 옵션을 source별 값으로 읽는다. 모르는 source·중복·빈 값은 오류다 — 오타가
/// 조용히 기본 이름으로 돌아가 다른 데이터셋을 가리키지 않게 한다.
fn source_assignments(
    flag: &str,
    values: &[String],
    sources: &std::collections::BTreeSet<&str>,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut assignments = std::collections::BTreeMap::new();
    for value in values {
        let Some((source, assigned)) = value.split_once('=') else {
            bail!("{flag} expects SRC=VALUE, got '{value}'");
        };
        if !sources.contains(source) {
            let known: Vec<&str> = sources.iter().copied().collect();
            bail!(
                "{flag} names source '{source}', which is not in the merged graph (sources: {})",
                known.join(", ")
            );
        }
        if assigned.trim().is_empty() {
            bail!("{flag} for source '{source}' needs a nonempty value");
        }
        if assignments
            .insert(source.to_owned(), assigned.to_owned())
            .is_some()
        {
            bail!("{flag} names source '{source}' more than once");
        }
    }
    Ok(assignments)
}

/// 계보 작업을 RunEvent로 만든다. 생산자와 facet 설명 URL은 이 도구 버전을 가리킨다.
///
/// 서로 다른 데이터셋이 같은 (namespace, 이름)을 얻으면 소비자가 둘을 한 데이터셋으로 합쳐
/// 없는 계보를 그린다. 서로 다른 source끼리의 겹침은 source 옵션으로 풀 수 있으므로 내보내지
/// 않는다. 단일 그래프나 한 source 안의 겹침은 이름 안의 `.` 때문이라 어떤 옵션으로도 풀 수
/// 없으므로, 출력과 종료 코드는 그대로 두고 stderr로 알린다.
fn lineage_events(
    graph: &Graph,
    names: &LineageNames<'_>,
    sources: std::collections::BTreeMap<String, export::openlineage::SourceNaming>,
    event_time: &str,
) -> Result<export::openlineage::Events> {
    let version = env!("CARGO_PKG_VERSION");
    let producer = format!("https://github.com/ictechgy/schemagraph/tree/v{version}");
    let facet_url = format!(
        "https://github.com/ictechgy/schemagraph/blob/v{version}/ANALYSIS.md#export-lineage-to-openlineage"
    );
    let context = export::openlineage::EventContext {
        namespace: names.namespace,
        database: names.database,
        sources,
        event_time,
        producer: &producer,
        analysis_facet_url: &facet_url,
    };
    let jobs = analysis::lineage::jobs(graph);
    let collisions = export::openlineage::identity_collisions(graph, &jobs, &context);
    let (across, within): (Vec<_>, Vec<_>) = collisions
        .iter()
        .partition(|collision| collision.across_sources);
    let list = |collisions: &[&export::openlineage::IdentityCollision]| {
        let lines: Vec<String> = collisions.iter().map(ToString::to_string).collect();
        lines.join("; ")
    };
    if !across.is_empty() {
        bail!(
            "OpenLineage names would merge datasets of different sources; give those sources distinct --source-namespace values or distinct --source-database values without dots: {}",
            list(&across)
        );
    }
    if !within.is_empty() {
        eprintln!(
            "note: {} OpenLineage dataset name(s) are shared by distinct objects because dots inside their schema or object names blur the name boundary; no naming option can separate them, so consumers will merge them: {}",
            within.len(),
            list(&within)
        );
    }
    Ok(export::openlineage::events(
        graph,
        &jobs,
        &context,
        content_run_id,
    ))
}

/// 이벤트를 한 줄에 하나씩 쓴다. `-`나 생략은 stdout이다.
fn write_ndjson(events: &[serde_json::Value], output: Option<&str>) -> Result<()> {
    let write = |writer: &mut dyn Write| -> Result<()> {
        for event in events {
            serde_json::to_writer(&mut *writer, event)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
        Ok(())
    };
    match output::file_path(output) {
        Some(path) => output::atomic_write(path, write),
        None => write(&mut BufWriter::new(std::io::stdout().lock())),
    }
}

/// 이벤트에 담지 못한 계보 공백을 stderr로 알린다 — 출력 파일은 결정적으로 남긴다.
fn report_lineage_gaps(graph: &Graph, result: &export::openlineage::Events) {
    let names = |ids: &[schemagraph_core::VertexId]| {
        ids.iter()
            .map(|id| id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !result.indirect_omitted.is_empty() {
        eprintln!(
            "note: join/filter columns of {} routine job(s) were not exported because the graph does not record which statement a condition belongs to: {}",
            result.indirect_omitted.len(),
            names(&result.indirect_omitted)
        );
    }
    if !result.incomplete.is_empty() {
        eprintln!(
            "note: {} job(s) have incomplete SQL analysis and may miss lineage; see their schemagraphAnalysis job facet: {}",
            result.incomplete.len(),
            names(&result.incomplete)
        );
    }
    if !graph.limitations().is_empty() {
        eprintln!(
            "note: the graph records {} collection limitation(s); read graph.json limitations before treating missing lineage as absent",
            graph.limitations().len()
        );
    }
}

/// 이벤트 내용(runId 제외)의 SHA-256으로 RFC 9562 버전 8 UUID를 만든다.
///
/// 같은 내용은 같은 runId가 되어 재적재해도 소비자 쪽에서 중복 실행이 생기지 않는다.
/// serde_json 맵은 키가 정렬돼 있어 직렬화가 결정적이다.
fn content_run_id(event: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(event.to_string().as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// RFC 3339 날짜-시각인지 확인한다 — 필드 범위와 선택적 소수 초, `Z` 또는 `±HH:MM`.
///
/// 바이트 단위로만 읽어 비ASCII 입력에서도 패닉하지 않는다. 형식이 맞지 않는 값을
/// 싣으면 시각을 파싱하는 소비자가 이벤트 전체를 거부한다.
fn validate_rfc3339(value: &str) -> Result<&str> {
    let bytes = value.as_bytes();
    let date_time = bytes.len() >= 19 && rfc3339_date_time(&bytes[..19]);
    if date_time && rfc3339_zone(&bytes[19..]) {
        Ok(value)
    } else {
        bail!("--event-time must be RFC 3339, such as 2026-09-25T00:00:00Z; got '{value}'")
    }
}

/// 두 자리 십진수를 읽는다.
fn two_digits(high: u8, low: u8) -> Option<u32> {
    (high.is_ascii_digit() && low.is_ascii_digit())
        .then(|| u32::from(high - b'0') * 10 + u32::from(low - b'0'))
}

/// `YYYY-MM-DDTHH:MM:SS`의 구분자와 필드 범위를 검사한다.
fn rfc3339_date_time(b: &[u8]) -> bool {
    let in_range = |at: usize, low: u32, high: u32| {
        two_digits(b[at], b[at + 1]).is_some_and(|n| (low..=high).contains(&n))
    };
    b[..4].iter().all(u8::is_ascii_digit)
        && (b[4], b[7], b[13], b[16]) == (b'-', b'-', b':', b':')
        && matches!(b[10], b'T' | b't')
        && in_range(5, 1, 12)
        && in_range(8, 1, 31)
        && in_range(11, 0, 23)
        && in_range(14, 0, 59)
        && in_range(17, 0, 60)
}

/// 초 뒤의 선택적 소수부와 `Z`/`±HH:MM` 시간대를 검사한다.
fn rfc3339_zone(rest: &[u8]) -> bool {
    let fraction = match rest.first() {
        Some(b'.') => 1 + rest[1..].iter().take_while(|b| b.is_ascii_digit()).count(),
        _ => 0,
    };
    if fraction == 1 {
        return false;
    }
    match &rest[fraction..] {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            two_digits(*h1, *h2).is_some_and(|h| h <= 23)
                && two_digits(*m1, *m2).is_some_and(|m| m <= 59)
        }
        _ => false,
    }
}

/// bridge-facts 계약이 요구하는 현재 시각의 RFC 3339 UTC 타임스탬프를 만든다.
fn rfc3339_utc_now() -> Result<String> {
    rfc3339_utc_at(std::time::SystemTime::now())
}

/// 주어진 시각을 RFC 3339 UTC로 만든다. 시계가 epoch 이전이면 실패한다 —
/// 1970년으로 대체하면 `generatedAt`이 관측이 아니라 거짓 값이 된다.
fn rfc3339_utc_at(time: std::time::SystemTime) -> Result<String> {
    let elapsed = time.duration_since(std::time::UNIX_EPOCH).map_err(|_| {
        anyhow!(
            "system clock is before 1970-01-01; cannot stamp generatedAt — fix the host clock and retry"
        )
    })?;
    // RFC 3339 연도는 네 자리라 9999년을 넘는 시각은 형식을 지킬 수 없다 —
    // 다섯 자리 연도를 싣지 않고 같은 원인으로 거절한다.
    let seconds = i64::try_from(elapsed.as_secs())
        .ok()
        .filter(|seconds| *seconds <= LAST_RFC3339_SECOND)
        .ok_or_else(|| {
            anyhow!(
                "system clock is beyond 9999-12-31; cannot stamp generatedAt — fix the host clock and retry"
            )
        })?;
    Ok(rfc3339_from_unix_seconds(seconds))
}

/// RFC 3339 네 자리 연도로 표현할 수 있는 마지막 Unix 초(9999-12-31T23:59:59Z)다.
const LAST_RFC3339_SECOND: i64 = 253_402_300_799;

/// Unix 초를 RFC 3339 UTC 문자열로 바꾼다.
/// 달력 변환은 외부 의존 없이 표준 civil 알고리즘으로 처리한다.
fn rfc3339_from_unix_seconds(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Unix 일수를 그레고리력 (year, month, day)로 변환한다 — Howard Hinnant의
/// civil_from_days 알고리즘이다.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

/// 프로브가 만든 catalog document를 읽는다. 단일 JSON과 NDJSON(행 단위)을
/// 자동으로 구분하고, 버전이 다르면 명확히 거절한다 — 조용히 읽으면 스키마가
/// 어긋난 채 그래프가 나와 소비자가 모른다.
fn load_document(path: &std::path::Path) -> Result<source::CatalogDocument> {
    let mut reader = open_catalog(path)?;
    let probe = SnapshotProbe::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader));
    reader.rewind().context("cannot rewind catalog input")?;
    // 잘못된 입력은 아래 실제 리더가 상세 오류를 내므로 형식 탐색 실패를 여기서 확정하지 않는다.
    if probe.is_ok_and(|probe| probe.kind.as_deref() == Some("document")) {
        return source::ndjson::document_from_reader(reader)
            .map_err(|error| anyhow!("invalid NDJSON catalog {}: {error}", path.display()));
    }
    source::codec::document_from_reader(reader)
        .map_err(|error| anyhow!("invalid catalog document {}: {error}", path.display()))
}

fn load_graph(path: &std::path::Path) -> Result<Graph> {
    let doc: GraphDoc = serde_json::from_reader(open_reader(path)?)
        .with_context(|| format!("failed to parse graph.json: {}", path.display()))?;
    graph_from_checked_doc(doc)
}

/// graph.json을 읽으면서 같은 바이트의 SHA-256(소문자 16진수)을 함께 구한다.
///
/// 해시를 따로 한 번 더 읽으면 그 사이에 파일이 바뀌어 해시와 그래프가 어긋날 수 있다.
/// 파서가 읽는 바이트를 그대로 해시에 흘리고, 파서가 멈춘 뒤 남은 바이트(끝 공백)까지
/// 읽어 파일 전체의 해시가 되게 한다.
fn load_graph_with_sha256(path: &std::path::Path) -> Result<(Graph, String)> {
    use sha2::{Digest, Sha256};
    let mut reader = HashingReader {
        inner: open_reader(path)?,
        hasher: Sha256::new(),
    };
    let doc: GraphDoc = serde_json::from_reader(&mut reader)
        .with_context(|| format!("failed to parse graph.json: {}", path.display()))?;
    std::io::copy(&mut reader, &mut std::io::sink())
        .with_context(|| format!("cannot finish reading {}; check the file", path.display()))?;
    let digest = reader.hasher.finalize();
    let hex = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((graph_from_checked_doc(doc)?, hex))
}

/// 읽은 바이트를 해시에 흘리는 reader.
struct HashingReader<R> {
    inner: R,
    hasher: sha2::Sha256,
}

impl<R: std::io::Read> std::io::Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        let count = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        Ok(count)
    }
}

/// graph.json 버전을 확인하고 그래프로 바꾼다.
fn graph_from_checked_doc(doc: GraphDoc) -> Result<Graph> {
    if !matches!(doc.version, 1 | export::GRAPH_VERSION) {
        bail!(
            "graph.json version {} differs from this binary ({}); scan again",
            doc.version,
            export::GRAPH_VERSION
        );
    }
    Ok(export::graph_from_doc(&doc))
}

fn render_graph(path: &std::path::Path, format: GraphFormat, level: Option<Level>) -> Result<i32> {
    let graph = load_graph(path)?;
    let projected = if matches!(&format, GraphFormat::Html) && level.is_none() {
        graph
    } else {
        graph.project(level.unwrap_or(Level::Object))
    };
    let out = match format {
        GraphFormat::Mermaid => export::mermaid::to_mermaid(&projected),
        GraphFormat::Dot => to_dot(&projected),
        GraphFormat::Json => {
            write_graph_output("-", &projected)?;
            return Ok(0);
        }
        GraphFormat::Html => {
            export::html::write_html(std::io::stdout().lock(), &projected)?;
            return Ok(0);
        }
    };
    println!("{out}");
    Ok(0)
}

/// graphviz dot 출력 — mermaid와 같은 규칙으로 의존 간선만 그린다.
fn to_dot(g: &Graph) -> String {
    let mut out = String::from("digraph schemagraph {\n    rankdir=LR;\n");
    for edge in g.edges() {
        if !edge.kind.is_dependency() {
            continue;
        }
        out.push_str(&format!(
            "    {} -> {} [label={}];\n",
            dot_quoted(edge.from.as_str()),
            dot_quoted(edge.to.as_str()),
            dot_quoted(export::edge_kind_str(edge.kind)),
        ));
    }
    out.push_str("}\n");
    out
}

/// 값을 DOT 따옴표 문자열 하나로 싣는다.
///
/// Graphviz 어휘 분석기는 따옴표 문자열 안의 `\"`를 따옴표로, `\\`를 짝으로 읽고
/// 역슬래시+개행은 줄 이음으로 지운다. 정점 id에는 카탈로그 식별자나 graph.json 원문이
/// 그대로 오므로 따옴표·역슬래시를 escape하지 않으면 id가 문자열을 닫아 속성이나 가짜
/// 노드를 주입한다. 줄바꿈은 Graphviz 라벨 escape(`\n`, `\r`)로, 다른 제어 문자는
/// `\uXXXX` 글자로 바꿔 간선 문장이 한 줄에 머물고 렌더한 SVG에 날 제어 문자가 들어가지
/// 않게 한다. 다른 글자는 그대로 두므로 escape할 글자가 없는 id의 출력은 전과 같다.
fn dot_quoted(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        match character {
            '"' | '\\' => quoted.extend(['\\', character]),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            _ if character.is_control() => {
                quoted.push_str(&format!("\\u{:04X}", u32::from(character)));
            }
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

fn query(
    name: &str,
    path: &std::path::Path,
    depth: u32,
    max: usize,
    max_visited: usize,
    max_examined_edges: usize,
) -> Result<i32> {
    let cancel = cancellation::install()?;
    let graph = load_graph(path)?;
    match analysis::resolve(&graph, name) {
        Resolve::Found(id) => {
            let budget = analysis::budget::Budget {
                max_visited,
                max_examined_edges,
            };
            let dependents =
                analysis::budget::walk(&graph, &id, depth, max, true, budget, Some(cancel));
            let dependencies =
                analysis::budget::walk(&graph, &id, depth, max, false, budget, Some(cancel));
            let mut self_edges: Vec<_> = graph
                .outgoing(&id)
                .iter()
                .filter(|edge| edge.to == id && edge.kind.is_dependency())
                .map(|edge| edge.kind)
                .collect();
            self_edges.sort();
            self_edges.dedup();
            let value = export::budgeted_query_to_value(
                graph
                    .vertex(&id)
                    .expect("resolve verified the query subject"),
                &dependents,
                &dependencies,
                depth,
                &self_edges,
                graph.limitations(),
            );
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(0)
        }
        Resolve::NotFound { candidates } => {
            let value = export::not_found_value(name, &candidates, graph.limitations());
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(1)
        }
    }
}

/// impact — query와 같은 resolve 경로를 타고, 결과만 역방향 클로저로 다르다.
/// `agent`면 같은 보고를 JSON 대신 압축 텍스트로 쓰고, 종료 코드는 같다.
fn impact(
    name: &str,
    path: &std::path::Path,
    max: usize,
    budget: analysis::budget::Budget,
    agent: bool,
) -> Result<i32> {
    let cancel = cancellation::install()?;
    let graph = load_graph(path)?;
    match analysis::resolve(&graph, name) {
        Resolve::Found(id) => {
            let report =
                analysis::budget::walk(&graph, &id, u32::MAX, max, true, budget, Some(cancel));
            let subject = graph
                .vertex(&id)
                .expect("resolve verified the impact subject");
            if agent {
                print!(
                    "{}",
                    export::agent::impact(subject, &report, graph.limitations())
                );
                return Ok(0);
            }
            let value = export::budgeted_impact_to_value(subject, &report, graph.limitations());
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(0)
        }
        Resolve::NotFound { candidates } => {
            if agent {
                print!(
                    "{}",
                    export::agent::not_found(name, &candidates, graph.limitations())
                );
                return Ok(1);
            }
            let value = export::not_found_value(name, &candidates, graph.limitations());
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(1)
        }
    }
}

/// 기본 JSON·agent 형식의 subject 하나를 꺼낸다. `output`은 오류 문구에 쓰는 출력 이름이다.
///
/// 기본 `schemagraph-query`·`schemagraph-impact` 문서는 subject가 하나인 계약이라 여러
/// 이름을 받지 않는다. language-traversal 전용 머리 값도 여기서 거절한다.
fn single_subject<'a>(output: &str, names: &'a [String], report: &ReportArgs) -> Result<&'a str> {
    let unused = [
        ("--project", report.project.is_some()),
        ("--revision", report.revision.is_some()),
        ("--generated-at", report.generated_at.is_some()),
    ];
    if let Some((flag, _)) = unused.iter().find(|(_, given)| *given) {
        bail!("{flag} applies only to --format language-traversal; add --format language-traversal or drop {flag}");
    }
    match names {
        [name] => Ok(name),
        _ => bail!(
            "{output} reports one subject but {} were given; pass one name, or add --format language-traversal for several",
            names.len()
        ),
    }
}

/// `language-traversal` 요청의 탐색 입력.
struct TraversalRequest<'a> {
    names: &'a [String],
    graph: &'a Path,
    direction: export::language_traversal::Direction,
    depth: u32,
    max: usize,
    budget: analysis::budget::Budget,
}

/// language-traversal 문서에 해석하지 못한 subject가 있을 때의 종료 코드.
///
/// isthmus 계열의 다른 순회 생산자(rustograph·tsograph·cartograph 등)는 모르는 root가
/// 섞이면 나머지 root로 순회한 문서를 쓰고 64로 끝난다. isthmus capture는 기본 설정에서
/// root-not-found를 기록한 순회 문서와 함께 온 64만 부분 성공으로 받고, 1은 단계 실패로
/// 본다. 그래서 이 형식에서만 기본 JSON notFound의 1 대신 계열 값을 쓴다. 사용법 오류는
/// 이 저장소 계약대로 2로 둔다 — 계열에서는 문서 없는 사용법 오류도 64지만, 여기서 64는
/// 언제나 출력된 문서와 함께 온다(취소는 130이 덮는다).
const ROOT_NOT_FOUND_EXIT_CODE: i32 = 64;

/// 여러 subject를 한 번의 다중 루트 탐색으로 돌려 language-traversal 문서를 출력한다.
///
/// 해석하지 못한 subject가 있어도 문서를 낸다 — 그 루트는 `symbol` 없이 자리를 지키고
/// limitation과 `root-not-found`로 보고된다. 그때는 문서를 출력한 뒤 64
/// ([`ROOT_NOT_FOUND_EXIT_CODE`])를 돌려준다. 기본 JSON notFound의 1과 다른 이유는 상수
/// 주석에 있다.
fn language_traversal(request: &TraversalRequest, options: &ReportArgs) -> Result<i32> {
    let cancel = cancellation::install()?;
    let project = canonical_project(options.project.as_deref().unwrap_or(Path::new(".")))?;
    let generated_at = traversal_generated_at(options.generated_at.as_deref())?;
    let (graph, graph_revision) = load_graph_with_sha256(request.graph)?;
    let (names, duplicates) = distinct_roots(&graph, request.names);
    if names.len() > export::language_traversal::MAX_ROOTS {
        bail!(
            "--format language-traversal carries at most {} roots but {} distinct subjects were given; split the request",
            export::language_traversal::MAX_ROOTS,
            names.len()
        );
    }
    let resolved = resolve_roots(&graph, &names);
    let ids: Vec<Option<schemagraph_core::VertexId>> =
        resolved.iter().map(|(id, _)| id.clone()).collect();
    let depth = request.depth.min(export::language_traversal::MAX_DEPTH);
    let mut report = analysis::traversal::walk_roots(
        &graph,
        &ids,
        depth,
        request.max.min(export::language_traversal::MAX_REACHED),
        request.direction.is_reverse(),
        request.budget,
        Some(cancel),
    );
    let (roots, notes) = root_inputs(&names, &resolved);
    let mut limitations = graph.limitations().to_vec();
    limitations.extend(notes);
    limitations.extend(duplicates);
    if depth < request.depth && report.beyond_depth {
        // 이유 목록은 정렬·중복 없음이 계약이다. 전파가 끊긴 이유로 이미 들어 있을 수 있다.
        let reasons = &mut report.truncation_reasons;
        if let Err(position) = reasons.binary_search_by(|reason| reason.as_str().cmp("depth-limit"))
        {
            reasons.insert(position, "depth-limit".to_owned());
        }
        limitations.push(export::language_traversal::depth_limitation());
    }
    let header = export::language_traversal::Header {
        tool_version: env!("CARGO_PKG_VERSION"),
        generated_at: &generated_at,
        project: &project,
        revision: options.revision.as_deref(),
        graph_revision: &graph_revision,
        direction: request.direction,
    };
    let value = export::language_traversal::to_value(&header, &roots, &report, &limitations);
    println!("{}", export::to_pretty_json(&value)?);
    Ok(if roots.iter().any(|root| root.resolved.is_none()) {
        ROOT_NOT_FOUND_EXIT_CODE
    } else {
        0
    })
}

/// `generatedAt` 값 — 주어졌으면 RFC 3339인지 확인하고, 없으면 현재 시각이다.
fn traversal_generated_at(given: Option<&str>) -> Result<String> {
    match given {
        Some(time) => validate_rfc3339(time).map(str::to_owned).map_err(|_| {
            anyhow!("--generated-at must be RFC 3339, such as 2026-09-27T00:00:00Z; got '{time}'")
        }),
        None => rfc3339_utc_now(),
    }
}

/// 해석 결과를 문서의 루트 항목과, 해석하지 못한 루트의 limitation 문구로 나눈다.
/// 루트 항목은 입력 순서 그대로라 순번이 명령행 위치와 같다.
fn root_inputs<'a>(
    names: &'a [String],
    resolved: &'a [(
        Option<schemagraph_core::VertexId>,
        Vec<schemagraph_core::VertexId>,
    )],
) -> (Vec<export::language_traversal::RootInput<'a>>, Vec<String>) {
    let mut roots = Vec::new();
    let mut notes = Vec::new();
    for (index, (name, (id, candidates))) in names.iter().zip(resolved).enumerate() {
        if id.is_none() {
            notes.push(export::language_traversal::root_not_found_limitation(
                index, name, candidates,
            ));
        }
        roots.push(export::language_traversal::RootInput {
            requested: name,
            resolved: id.as_ref(),
        });
    }
    (roots, notes)
}

/// 같은 정점(해석하지 못했으면 같은 원문)을 가리키는 subject는 첫 자리만 남기고, 뺀 것마다 문구를 만든다.
fn distinct_roots(graph: &Graph, names: &[String]) -> (Vec<String>, Vec<String>) {
    let mut positions = std::collections::BTreeMap::new();
    let mut kept = Vec::new();
    let mut notes = Vec::new();
    for name in names {
        let id = match analysis::resolve(graph, name) {
            Resolve::Found(id) => id.as_str().to_owned(),
            Resolve::NotFound { .. } => name.clone(),
        };
        match positions.get(&id) {
            Some(&index) => notes.push(export::language_traversal::duplicate_root_limitation(
                name, index,
            )),
            None => {
                positions.insert(id, kept.len());
                kept.push(name.clone());
            }
        }
    }
    (kept, notes)
}

/// subject마다 `resolve`를 적용한다. 해석하지 못하면 (None, 후보)다.
fn resolve_roots(
    graph: &Graph,
    names: &[String],
) -> Vec<(
    Option<schemagraph_core::VertexId>,
    Vec<schemagraph_core::VertexId>,
)> {
    names
        .iter()
        .map(|name| match analysis::resolve(graph, name) {
            Resolve::Found(id) => (Some(id), Vec::new()),
            Resolve::NotFound { candidates } => (None, candidates),
        })
        .collect()
}

/// project 루트를 realpath로 정규화한다 — `facts --project`와 같은 규칙이라 두 문서의
/// `project`가 문자열로 일치한다.
fn canonical_project(project: &Path) -> Result<String> {
    let path = std::fs::canonicalize(project).with_context(|| {
        format!(
            "cannot resolve --project {}; pass an existing directory",
            project.display()
        )
    })?;
    Ok(path.to_string_lossy().into_owned())
}

/// 이름 패턴으로 정점을 찾아 출력한다. 일치가 없어도 성공(0)이다 —
/// 빈 결과는 유효한 답이고, 수집 공백은 `limitations`로 따로 전달된다.
fn search(
    pattern: &str,
    path: &std::path::Path,
    kind: Option<&str>,
    detail: export::search::SearchDetail,
    max: usize,
) -> Result<i32> {
    let kind = parse_search_filters(pattern, kind)?;
    let graph = load_graph(path)?;
    let query = analysis::search::SearchQuery {
        pattern,
        kind,
        max,
        count_neighbors: detail == export::search::SearchDetail::Summary,
    };
    let report = analysis::search::search(&graph, query);
    let value = export::search::to_value(&report, pattern, kind, detail, graph.limitations());
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(0)
}

/// 검색 패턴과 종류 필터를 검증한다. CLI와 MCP가 같은 규칙으로 거절하도록 한곳에 둔다.
/// 종류 라벨은 패턴처럼 대소문자를 무시한다.
pub(crate) fn parse_search_filters(
    pattern: &str,
    kind: Option<&str>,
) -> Result<Option<schemagraph_core::VertexKind>> {
    if pattern.trim().is_empty() {
        bail!("search pattern must be nonempty; pass a name fragment or a glob such as 'public.*'");
    }
    kind.map(|kind| {
        export::vertex_kind_parse(&kind.to_ascii_lowercase()).ok_or_else(|| {
            anyhow!(
                "unknown vertex kind '{kind}'; use one of {}",
                export::VERTEX_KIND_LABELS.join(", ")
            )
        })
    })
    .transpose()
}

fn dead(
    path: &std::path::Path,
    max: usize,
    strict: bool,
    policy: &analysis::RetentionPolicy,
) -> Result<i32> {
    let graph = load_graph(path)?;
    let report = analysis::dead_with_policy(&graph, max, policy);
    println!(
        "{}",
        serde_json::to_string_pretty(&export::dead_to_value(&report))?
    );
    Ok(if strict && report.unsuppressed_count > 0 {
        1
    } else {
        0
    })
}

/// 통계 창 안에서 읽힌 기록이 없는 테이블·인덱스를 출력한다.
/// strict는 후보가 있으면 1이다 — 판정이 아니라 검토가 필요하다는 신호다.
fn unused(path: &std::path::Path, max: usize, strict: bool) -> Result<i32> {
    let graph = load_graph(path)?;
    let report = analysis::unused::unused(&graph, max);
    let value = export::unused::to_value(&report, graph.limitations());
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(if strict && report.total > 0 { 1 } else { 0 })
}

fn diagnostics(path: &std::path::Path, name: Option<&str>) -> Result<i32> {
    let graph = load_graph(path)?;
    let id = match name.map(|name| (name, analysis::resolve(&graph, name))) {
        Some((_, Resolve::Found(id))) => Some(id),
        Some((name, Resolve::NotFound { candidates })) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&export::not_found_value(
                    name,
                    &candidates,
                    graph.limitations()
                ))?
            );
            return Ok(1);
        }
        None => None,
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&export::diagnostics::report(&graph, id.as_ref()))?
    );
    Ok(0)
}

fn explain(path: &std::path::Path, name: &str, max: usize) -> Result<i32> {
    let graph = load_graph(path)?;
    match analysis::resolve(&graph, name) {
        Resolve::Found(id) => {
            let report = analysis::paths::explain(&graph, &id, max)
                .expect("resolve verified the subject exists");
            println!(
                "{}",
                serde_json::to_string_pretty(&export::explain::explanation_value(&report, &graph))?
            );
            Ok(0)
        }
        Resolve::NotFound { candidates } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&export::not_found_value(
                    name,
                    &candidates,
                    graph.limitations()
                ))?
            );
            Ok(1)
        }
    }
}

fn path_report(
    path: &std::path::Path,
    from: &str,
    to: &str,
    options: analysis::paths::SearchOptions,
) -> Result<i32> {
    let cancel = cancellation::install()?;
    let graph = load_graph(path)?;
    let mut endpoints = Vec::new();
    for name in [from, to] {
        match analysis::resolve(&graph, name) {
            Resolve::Found(id) => endpoints.push(id),
            Resolve::NotFound { candidates } => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&export::not_found_value(
                        name,
                        &candidates,
                        graph.limitations()
                    ))?
                );
                return Ok(1);
            }
        }
    }
    let report =
        analysis::paths::paths(&graph, &endpoints[0], &endpoints[1], options, Some(cancel));
    println!(
        "{}",
        serde_json::to_string_pretty(&export::explain::path_value(&report))?
    );
    Ok(0)
}

fn stats(path: &std::path::Path) -> Result<i32> {
    let graph = load_graph(path)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&export::stats_to_value(&graph))?
    );
    Ok(0)
}

/// 입력 파일이 graph.json인지 catalog document인지 꼴로 판별한다 —
/// 두 산출물은 계약이 달라 같은 명령으로 비교할 수 없다.
fn snapshot_kind(path: &std::path::Path) -> Result<SnapshotKind> {
    let probe = SnapshotProbe::deserialize(&mut serde_json::Deserializer::from_reader(
        open_catalog(path)?,
    ))
    .with_context(|| format!("invalid snapshot {}", path.display()))?;
    if probe.kind.as_deref() == Some("document") {
        return Ok(SnapshotKind::Document);
    }
    if probe.vertices.is_some() && probe.edges.is_some() {
        Ok(SnapshotKind::Graph)
    } else if probe.schemas.is_some() {
        Ok(SnapshotKind::Document)
    } else {
        bail!(
            "unknown snapshot shape: {}; expected graph.json (vertices/edges) or a catalog document (schemas)",
            path.display()
        )
    }
}

enum SnapshotKind {
    Graph,
    Document,
}

// 큰 배열·몸체는 IgnoredAny로 건너뛰고 형식 구분에 필요한 키만 보관한다.
#[derive(Deserialize)]
struct SnapshotProbe {
    #[serde(rename = "type")]
    kind: Option<String>,
    vertices: Option<serde::de::IgnoredAny>,
    edges: Option<serde::de::IgnoredAny>,
    schemas: Option<serde::de::IgnoredAny>,
}

/// 카탈로그 문서와 graph.json 입력의 상한. 실제 스냅샷보다 훨씬 크게 잡아, 잘못 가리킨 파일이
/// 메모리를 다 쓰기 전에 멈추는 역할만 한다.
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// 형식을 가린 뒤 다시 읽어야 하는 스냅샷을 연다. 파이프는 되감거나 다시 열 수 없어, 받아 두면 쓰는
/// 쪽을 끝없이 기다리거나 앞부분을 잃은 채 읽는다. 그래서 정규 파일만 받는다.
fn open_catalog(path: &std::path::Path) -> Result<BufReader<source::imports::BoundedFile>> {
    let file = source::imports::open_regular_file(path, MAX_SNAPSHOT_BYTES).with_context(|| {
        format!(
            "cannot open input {}; pass a readable regular file, because it is read twice",
            path.display()
        )
    })?;
    Ok(BufReader::new(file))
}

/// 한 번만 읽는 그래프를 연다. 셸의 `<(…)`나 FIFO로 넘긴 그래프도 받고, 크기 상한은 똑같이 지킨다.
fn open_reader(path: &std::path::Path) -> Result<BufReader<source::imports::BoundedFile>> {
    let file =
        source::imports::open_bounded_stream(path, MAX_SNAPSHOT_BYTES).with_context(|| {
            format!(
                "cannot open input {}; check the path and permissions",
                path.display()
            )
        })?;
    Ok(BufReader::new(file))
}

/// diff — 같은 종류의 산출물 둘을 비교한다. usage는 델타에서 뺀다 —
/// 카운트·시각은 관측 부속물이라 항상 달라 스키마 델타를 묻는다.
fn diff(old_path: &std::path::Path, new_path: &std::path::Path, strict: bool) -> Result<i32> {
    let (old_kind, new_kind) = (snapshot_kind(old_path)?, snapshot_kind(new_path)?);
    if std::mem::discriminant(&old_kind) != std::mem::discriminant(&new_kind) {
        bail!("graph.json and a catalog document cannot be compared; diff two snapshots of the same kind");
    }
    let (value, changed) = match old_kind {
        SnapshotKind::Graph => {
            let report = analysis::diff_graph(&load_graph(old_path)?, &load_graph(new_path)?);
            let changed = !report.vertices_added.is_empty()
                || !report.vertices_removed.is_empty()
                || !report.vertices_changed.is_empty()
                || !report.edges_added.is_empty()
                || !report.edges_removed.is_empty();
            (export::graph_diff_to_value(&report), changed)
        }
        SnapshotKind::Document => {
            let report =
                source::diff::diff_documents(&load_document(old_path)?, &load_document(new_path)?);
            let changed =
                report.summary.added + report.summary.removed + report.summary.changed > 0;
            (serde_json::to_value(&report)?, changed)
        }
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(if strict && changed { 1 } else { 0 })
}

fn cycles(path: &std::path::Path, level: Level, strict: bool) -> Result<i32> {
    let graph = load_graph(path)?;
    let report = analysis::cycles(&graph, level);
    println!(
        "{}",
        serde_json::to_string_pretty(&export::cycles_to_value(&report))?
    );
    Ok(if strict && !report.cycles.is_empty() {
        1
    } else {
        0
    })
}

/// TOML 규칙 파일의 형태 — [[rule]] 테이블 목록. kinds를 빼면 모든
/// 의존성 간선을 대상으로 한다(Contains·Inferred는 어차피 판정 밖).
#[derive(serde::Deserialize)]
struct RulesFile {
    #[serde(default)]
    rule: Vec<RuleToml>,
}

/// 규칙 하나의 파일 표현 — name/from/to는 필수, kinds는 선택.
#[derive(serde::Deserialize)]
struct RuleToml {
    name: String,
    from: String,
    to: String,
    kinds: Option<Vec<String>>,
}

/// 규칙 파일을 analysis::Rule로 변환한다. 모르는 간선 종류는 명확한
/// 오류로 — 조용히 무시하면 규칙이 느슨해지는데 사용자는 엄격해졌다고 믿는다.
fn load_rules(path: &std::path::Path) -> Result<Vec<analysis::Rule>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read rules file: {}", path.display()))?;
    let file: RulesFile = toml::from_str(&text)
        .with_context(|| format!("failed to parse rules file TOML: {}", path.display()))?;
    file.rule
        .iter()
        .map(|r| {
            let kinds = r
                .kinds
                .as_ref()
                .map(|ks| {
                    ks.iter()
                        .map(|k| {
                            export::edge_kind_parse(k).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "rule '{}': unknown edge kind '{k}'; use \
                                     references|reads|writes|calls|fires|uses-sequence|uses-type",
                                    r.name
                                )
                            })
                        })
                        .collect::<Result<std::collections::BTreeSet<_>>>()
                })
                .transpose()?;
            Ok(analysis::Rule {
                name: r.name.clone(),
                from: r.from.clone(),
                to: r.to.clone(),
                kinds,
            })
        })
        .collect()
}

/// 규칙을 검사한다. 레벨을 주면 투영한 그래프에서 검사해 같은 객체 쌍의 컬럼 간선을
/// 하나로 묶고, 보고에 그 `level`을 싣는다. 주지 않으면 기록된 간선 그대로다.
fn rules(
    path: &std::path::Path,
    config: &std::path::Path,
    strict: bool,
    level: Option<Level>,
) -> Result<i32> {
    let graph = load_graph(path)?;
    let rule_set = load_rules(config)?;
    let report = match level {
        Some(level) => {
            let projected = graph.project(level);
            let mut report = analysis::rules(&projected, &rule_set);
            report
                .limitations
                .extend(unmatched_rule_patterns(&projected, &rule_set, level));
            report
        }
        None => analysis::rules(&graph, &rule_set),
    };
    let mut value = export::rules_to_value(&report);
    if let Some(level) = level {
        value["level"] = serde_json::json!(export::level_label(level));
    }
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(if strict && !report.violations.is_empty() {
        1
    } else {
        0
    })
}

/// 투영한 레벨의 어떤 정점에도 맞지 않는 규칙 패턴. 레벨을 바꾸면 정점 id 모양이 달라져
/// (`public.*`는 스키마 정점 `public`에 맞지 않는다) 위반 0건이 통과처럼 보이므로 알린다.
fn unmatched_rule_patterns(
    graph: &Graph,
    rule_set: &[analysis::Rule],
    level: Level,
) -> Vec<String> {
    let label = export::level_label(level);
    let matches_any = |pattern: &str| {
        graph
            .vertices()
            .any(|vertex| analysis::glob_match(pattern, vertex.id.as_str()))
    };
    let mut notes = Vec::new();
    for rule in rule_set {
        for (side, pattern) in [("from", &rule.from), ("to", &rule.to)] {
            if !matches_any(pattern) {
                notes.push(format!(
                    "rule '{}': {side} pattern '{pattern}' matches no {label}-level vertex",
                    rule.name
                ));
            }
        }
    }
    notes
}

fn write_graph_output(output: &str, graph: &Graph) -> Result<()> {
    if output == "-" {
        write_graph(BufWriter::new(std::io::stdout().lock()), graph)
    } else {
        output::atomic_write(Path::new(output), |writer| write_graph(writer, graph))
    }
}

fn write_graph(mut writer: impl Write, graph: &Graph) -> Result<()> {
    export::stream::write_graph(&mut writer, graph)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemagraph_core::{Edge, EdgeKind, Evidence, EvidenceLayer, VertexId};

    /// 기대값은 Python `datetime.fromtimestamp(s, timezone.utc)`로 독립 계산했다 —
    /// 엔진 출력에서 역산하면 달력 변환 오류가 기대값에 그대로 복사된다.
    #[test]
    fn rfc3339_formats_epoch_leap_and_century_boundaries() {
        assert_eq!(rfc3339_from_unix_seconds(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339_from_unix_seconds(951_782_400),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(
            rfc3339_from_unix_seconds(1_790_207_999),
            "2026-09-23T23:59:59Z"
        );
        // 2100년은 윤년이 아니다 — 2월 28일 다음이 3월 1일이어야 한다.
        assert_eq!(
            rfc3339_from_unix_seconds(4_107_542_400),
            "2100-03-01T00:00:00Z"
        );
    }

    /// 시계가 1970년 이전이면 조용히 epoch 시각을 싣지 않고 원인을 담아 실패한다.
    #[test]
    fn clock_before_epoch_is_an_error_not_a_1970_timestamp() {
        let before_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        let error = rfc3339_utc_at(before_epoch).unwrap_err().to_string();
        assert!(error.contains("system clock"), "{error}");
    }

    /// RFC 3339 연도는 네 자리다 — 9999년 끝까지는 받고 그 다음 초부터는 거절한다.
    /// 경계값 253_402_300_799는 Python `datetime(9999,12,31,23,59,59, UTC)`로 계산했다.
    #[test]
    fn clock_beyond_year_9999_is_an_error_not_a_five_digit_year() {
        let last = std::time::UNIX_EPOCH + std::time::Duration::from_secs(253_402_300_799);
        assert_eq!(rfc3339_utc_at(last).unwrap(), "9999-12-31T23:59:59Z");
        let beyond = last + std::time::Duration::from_secs(1);
        let error = rfc3339_utc_at(beyond).unwrap_err().to_string();
        assert!(error.contains("system clock"), "{error}");
    }

    /// runId는 내용이 같으면 같고, RFC 9562 버전 8·변형 비트를 가진 UUID다.
    #[test]
    fn content_run_id_is_a_deterministic_version_8_uuid() {
        let event = serde_json::json!({"job": {"name": "s.report"}});
        let id = content_run_id(&event);
        assert_eq!(id, content_run_id(&event.clone()));
        assert_ne!(
            id,
            content_run_id(&serde_json::json!({"job": {"name": "s.other"}}))
        );
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('8'));
        assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
    }

    /// 주어진 간선만 가진 작은 그래프 — DOT 출력 검사에 쓴다.
    fn dot_graph(edges: &[(VertexId, VertexId, EdgeKind)]) -> Graph {
        let mut graph = Graph::new();
        for (from, to, kind) in edges {
            graph.add_edge(Edge {
                from: from.clone(),
                to: to.clone(),
                kind: *kind,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::Catalog,
                    detail: "fixture".into(),
                }],
            });
        }
        graph
    }

    /// Graphviz 어휘 분석기(scan.l)의 따옴표 문자열 규칙대로 한 줄을 토큰으로 나눈다.
    /// 문자열 안에서 `\"`는 따옴표, `\\`는 짝으로 읽고, 닫는 따옴표가 없으면 오류다.
    fn dot_tokens(line: &str) -> Result<Vec<String>, String> {
        let mut tokens = Vec::new();
        let mut characters = line.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                ' ' | '\t' => {}
                '"' => tokens.push(dot_quoted_token(&mut characters)?),
                '-' if characters.next_if_eq(&'>').is_some() => tokens.push("->".into()),
                '[' | ']' | '=' | ';' => tokens.push(character.to_string()),
                _ if character.is_alphanumeric() => {
                    let mut word = character.to_string();
                    while let Some(next) = characters.next_if(|next| next.is_alphanumeric()) {
                        word.push(next);
                    }
                    tokens.push(word);
                }
                _ => return Err(format!("unexpected {character:?} in {line:?}")),
            }
        }
        Ok(tokens)
    }

    /// 여는 따옴표 다음부터 닫는 따옴표까지를 원문 그대로(따옴표 포함) 돌려준다.
    fn dot_quoted_token(
        characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ) -> Result<String, String> {
        let mut token = String::from("\"");
        loop {
            match characters.next() {
                Some('\\') => {
                    token.push('\\');
                    token.push(characters.next().ok_or("dangling backslash")?);
                }
                Some('"') => {
                    token.push('"');
                    return Ok(token);
                }
                Some(character) => token.push(character),
                None => return Err(format!("unterminated quoted string {token:?}")),
            }
        }
    }

    /// 따옴표 토큰을 원래 id로 되돌린다 — escape가 손실 없이 왕복하는지 본다.
    fn dot_unquote(token: &str) -> String {
        let inner = &token[1..token.len() - 1];
        let mut value = String::new();
        let mut characters = inner.chars();
        while let Some(character) = characters.next() {
            if character != '\\' {
                value.push(character);
                continue;
            }
            match characters.next() {
                Some('n') => value.push('\n'),
                Some('r') => value.push('\r'),
                Some('u') => {
                    let hex: String = characters.by_ref().take(4).collect();
                    let code = u32::from_str_radix(&hex, 16).expect("four hex digits");
                    value.push(char::from_u32(code).expect("escaped scalar value"));
                }
                Some(other) => value.push(other),
                None => panic!("dangling backslash in {token:?}"),
            }
        }
        value
    }

    /// 따옴표·끝 역슬래시·개행·제어 문자가 든 id도 간선 문장 하나로 읽혀야 한다.
    /// 그대로 넣으면 식별자가 문자열을 닫고 속성(`[style=invis]`)이나 가짜 노드를 주입한다.
    #[test]
    fn dot_hostile_ids_stay_inside_one_edge_statement() {
        let ids = [
            VertexId::object("public", "x\" [style=invis] \"y"),
            VertexId::from_raw("public.trailing\\"),
            VertexId::from_raw("public.line\nbreak"),
            VertexId::from_raw("public.carriage\rreturn"),
            VertexId::from_raw("public.bell\u{7}tab\tdel\u{7f}"),
            VertexId::from_raw("public.\\\"pre-escaped\\\\"),
            VertexId::from_raw("public.continued\\\nline"),
        ];
        let edges: Vec<_> = (0..ids.len())
            .map(|index| {
                let to = ids[(index + 1) % ids.len()].clone();
                (ids[index].clone(), to, EdgeKind::Reads)
            })
            .collect();
        let graph = dot_graph(&edges);
        let dot = to_dot(&graph);
        let lines: Vec<&str> = dot.lines().collect();
        assert_eq!(lines.len(), edges.len() + 3, "{dot}");
        assert_eq!(lines[..2], ["digraph schemagraph {", "    rankdir=LR;"]);
        assert_eq!(lines[lines.len() - 1], "}");
        let mut decoded = Vec::new();
        for line in &lines[2..lines.len() - 1] {
            let tokens = dot_tokens(line).unwrap_or_else(|error| panic!("{error}\n{dot}"));
            let shape: Vec<&str> = tokens.iter().map(String::as_str).collect();
            assert!(
                matches!(shape[..], [_, "->", _, "[", "label", "=", _, "]", ";"]),
                "{line:?} tokenized as {shape:?}"
            );
            assert_eq!(dot_unquote(&tokens[6]), "reads");
            decoded.push((dot_unquote(&tokens[0]), dot_unquote(&tokens[2])));
        }
        let expected: Vec<_> = graph
            .edges()
            .iter()
            .map(|edge| (edge.from.as_str().to_owned(), edge.to.as_str().to_owned()))
            .collect();
        assert_eq!(decoded, expected);
    }

    /// escape할 글자가 없는 id·라벨은 기존 DOT 출력과 바이트가 같아야 한다.
    #[test]
    fn dot_plain_ids_keep_their_previous_bytes() {
        let orders = VertexId::object("public", "orders");
        let customers = VertexId::object("public", "customers");
        let total = VertexId::routine("app", None, "order.total", Some("integer"));
        let korean = VertexId::object("판매", "주문");
        let public = VertexId::schema("public");
        let graph = dot_graph(&[
            (orders.clone(), customers, EdgeKind::References),
            (total.clone(), orders.clone(), EdgeKind::Reads),
            (korean.clone(), total, EdgeKind::Calls),
            (orders.clone(), korean, EdgeKind::DerivesFrom),
            (public, orders, EdgeKind::Contains),
        ]);
        assert_eq!(
            to_dot(&graph),
            "digraph schemagraph {\n    rankdir=LR;\n    \
             \"app.order%2Etotal(integer)\" -> \"public.orders\" [label=\"reads\"];\n    \
             \"public.orders\" -> \"public.customers\" [label=\"references\"];\n    \
             \"public.orders\" -> \"판매.주문\" [label=\"derives-from\"];\n    \
             \"판매.주문\" -> \"app.order%2Etotal(integer)\" [label=\"calls\"];\n}\n"
        );
    }

    /// 이벤트 시각은 RFC 3339 형태만 받는다.
    #[test]
    fn event_time_accepts_rfc3339_only() {
        for good in ["2026-09-25T00:00:00Z", "2026-09-25T09:00:00.5+09:00"] {
            assert!(validate_rfc3339(good).is_ok(), "{good}");
        }
        for bad in [
            "2026-09-25",
            "2026-09-25 00:00:00Z",
            "yesterday",
            "2026-09-25T00:00:00",
            "2026-13-45T99:99:99garbageZ",
            "2026-09-25T00:00:00+ab:cd",
            "2026-09-25T00:00:00.Z",
            "é12345",
            "2026-09-25T00:00:00é12345",
        ] {
            assert!(validate_rfc3339(bad).is_err(), "{bad}");
        }
    }
}
