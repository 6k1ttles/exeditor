# Internal API contract

Fallible operations return `anyhow::Result`. Rows and byte offsets use `u64`, columns use `usize`. CSV row 0 includes the header when present. SQL row 0 is the first tuple. SQL column headings are separate metadata. One worker runs indexing, search, sorting or export. A separate worker opens the source and reads pages. A low-priority cache builder yields to both. The GUI never accesses mapped bytes.

## records.rs

A `RecordSource` represents one table with its own index and `DeltaBuffer`. Its `cursor` method creates an independent `RecordCursor`. Read at a known locator with `read_at(offset)` and continue at `next_offset` until `None`. `end_offset()` is the terminal locator. Call `validate()` before using a session.

`Record<B = Vec<u8>>` carries `offset`, `next_offset` and the encoded payload `bytes`. `RecordRef<'_>` borrows the payload until the cursor advances. `RowPosition { row, offset }` pairs a stable original ordinal with a locator. Filtering and sorting preserve this identity within the table. `decode` reads original cells, `fields_with_edits` applies a snapshot by ordinal, and `validate_fields` checks a complete proposed edit.

`RecordSource::declared_columns()` exposes SQL declaration headings. `nulls(record)` preserves the distinction between an omitted or NULL SQL field and the text `'NULL'`. CSV adapters use the default empty null mask.

`RecordCursor::set_sequential(bool)` is an optional read-ahead hint. `RecordSource::cache_origin()` defaults to `None` for transient adapters. A persistent implementation returns its immutable `Source` and `TableId`. `group_weight(record)` must be identical for mask capture and column construction.

## budget.rs and cache.rs

`Source::open_with_policy(path, options, DiskPolicy)` captures the roots, quotas and shared `Budget` for one handle. `Source::open` uses a fresh default policy. Clone one policy for concurrent documents in one engine. `Budget::reserve(bytes)` returns an RAII reservation or fails before allocation. `used()` reports admitted bytes. The base allowance is 768 MiB. Indexing and construction can use another 640 MiB. The ledger covers conservative working-set estimates, excluding OS file cache and unrelated GUI allocations.

`DiskPolicy.hdd` defaults to the source directory. The primary namespace is `.exeditor/<navigation key>`. `ssd` optionally names an existing folder. `file_quota` and `total_quota` default to 768 MiB and 8 GiB respectively, in bytes. Hot copies use a locked `.exeditor-hot-v1` namespace, grouped by source path across dialects and SQL tables. Admission includes existing files, partial writes and the complete new temporary object. Quota changes govern new writes. Navigation, manifests, group directories, query masks, compact `search.idx` summaries and `sort/*.order` files are eligible for SSD admission. Row and column packs, inverted postings, temporary runs and `sort/*.pages` stay in the primary namespace.

Call `cache::build(Arc<S>, rows, &IoScheduler, &JobControl, &BuildProgress)` after navigation is complete, using the original row count. CSV uses `SparseIndex::open` and `run_index`. SQL uses `SqlDump::scan` and a table handle. The generation requires a native version or a verified full-file digest. Its table identity includes the SQL declaration ordinal. The manifest commits an immutable `groups.dir` and HDD-only `columns.pack`. Groups contain up to 65,536 records and target 8 MiB of logical payload. One large record may occupy a group. Directory size is limited to 48 MiB.

`cache::build` also creates `search.idx` or upgrades a previous column generation. `BuildOutcome.summary_ready` reports primary summary availability for that call. Each group has a dictionary or a 2 KiB trigram Bloom filter per column and for the logical record. Saturated filters impose no restriction. Search summaries and postings include the Unicode lowercase version.

`cache::prepare(Arc<S>, rows, Accelerator, &IoScheduler, &JobControl, &BuildProgress)` builds or reuses one optional HDD object after navigation. `Accelerator::Rows` stores source records in `rows.pack`. `Accelerator::Column(i)` and `Accelerator::Record` select inverted trigrams for a zero-based column or the full record. `cache::targets(&CompiledFilter)` reports a row pack if needed and up to four useful posting scopes. The desktop requests postings on the second eligible query in the current table session. Other predicates still undergo exact evaluation.

`cache::cursor(&Arc<S>, prefer_pack, checkpoint)` returns a fallible `RecordCursor` with original locators. The callback checks cancellation during group reads. Missing or corrupt groups and unsuccessful optional reservations fall back to the original cursor. Writers publish only complete objects after source validation.

Use `IoScheduler::foreground()` and `job()` claims for interactive operations. The writer checks for active claims and post-scroll cooldown between chunks. The controller also pauses regular jobs for foreground reads. `BuildOutcome` distinguishes reuse and successful hot metadata publication. Cache errors leave the original table usable.

## storage.rs / csv.rs / index.rs
`Encoding` Copy enum Utf8, Windows1251. `CsvOptions { delimiter: u8, encoding: Encoding, max_record_bytes: usize }` Clone + Default (comma, UTF8, 8 MiB).
`Source::open(path: &Path, options: CsvOptions) -> Result<Arc<Source>>`; fields `pub path: PathBuf, pub len: u64, pub options: CsvOptions`. `Source::reader(self: &Arc<Self>) -> Reader`. Open metadata only, zero full scan. Source::validate() checks source hasn't changed.
`Reader::next_record(&mut self, offset: u64) -> Result<Option<Record>>`; `Record { pub offset: u64, pub next_offset: u64, pub bytes: Vec<u8> }` bytes excludes LF/CRLF, next_offset includes newline. Windowed memmap2 at most 8 MiB per Reader, records limited by options.max_record_bytes, SIMD memchr for boundaries respecting escaped quotes and multiline CSV.
`csv::decode_record(bytes: &[u8], options: &CsvOptions) -> Result<Vec<String>>` strict validation and field count cap 4096. `csv::encode_record(fields: &[String], options: &CsvOptions) -> Result<Vec<u8>>` no final newline. Encode errors for values not representable in selected encoding.
`SparseIndex::new(max_entries: usize)`, `observe(row: u64, offset: u64, next_offset: u64)`, `finish()`, `anchor(row:u64)->(u64,u64)`; getters `rows()->u64`, `scanned_bytes()->u64`, `complete()->bool`, `memory_bytes()->usize`, `stride()->u64`. Rows contiguous observed from 0. Initial stride 256; doubles by compacting when capacity reached. Shared type Arc<RwLock<SparseIndex>>. observe idempotent when repeated prefix scans. Index entries refer to logical CSV records, including quoted multiline fields.

`SparseIndex::new(max_entries)` creates a transient index. `SparseIndex::open(&Source)` opts into [rows.nav](ARCHITECTURE.md) with at most 8,388,608 offsets. `navigation()` reports `MemoryOnly`, `Pending`, `NativeHit`, `DigestHit`, `Saved` or `Unavailable`. Call `needs_index_job()` after preview. A validated native hit skips the scan. A short file may already be complete but still require a worker to publish the map. Only complete maps may be restored. `memory_bytes()` counts allocated offset capacity.

## sql.rs

`SqlDump::open(path, encoding)` builds a catalog synchronously. `SqlDump::scan(Arc<Source>, progress)` accepts an absolute-byte progress callback that can return an error to cancel. `tables()` returns handles in declaration order. The GUI opens `.sql` case-insensitively in its file worker, then displays one active table. SQL text is never executed.

`SqlTable` implements `RecordSource`. `name()`, `columns()` and `row_count()` describe a table. `navigation()` returns a complete ordinal index for the grid. `SqlCursor::read_at(n)` reads tuple n, returns continuation n + 1 and reaches EOF at `row_count()`. `RecordRef::bytes` is a private length-prefixed tuple frame valid until the next seek. Call `decode` on the same table. INSERT column lists are mapped to declaration order. SQL NULL and omitted columns render as `NULL` in the text grid. Empty strings stay empty. No defaults or expressions are evaluated.

Every INSERT and every group of up to 256 tuples has a restart point. Only complete SQL catalogs are published. The SQL index is session-local and independent of CSV `rows.nav`. Completed index pages share 32 MiB of RAM and overflow to an anonymous temporary file. Each table may retain a 32 KiB partial page. The directory is limited to 1,048,576 completed pages. Catalog limits are 2,048 tables, 4,096 columns per table, 4,096 source bytes per identifier and a 64 MiB schema and projection budget. The configured record limit applies to a tuple including its parentheses.

## delta.rs
`pub type Cell = (u64,usize); pub type DeltaSnapshot = BTreeMap<Cell, Arc<str>>;`
`DeltaBuffer::new(max_bytes: usize, history_bytes: usize)`, `set(row:u64,col:usize,original:&str,value:String)->Result<()>`, `get(row:u64,col:usize)->Option<&str>`, `undo()->bool`, `redo()->bool`, `snapshot()->DeltaSnapshot`, `len()->usize`, `is_empty()->bool`, `memory_bytes()->usize`, `history_bytes()->usize`, `can_undo()->bool`, `can_redo()->bool`, `revision()->u64`.
`last_change() -> Option<Cell>` identifies the cell that produced the current revision, including undo and redo. Rejected edits and no-ops preserve both values. `snapshot_row(row)` shares only the edited values in one row.

`set_limits(max_bytes, history_bytes)` adjusts limits without discarding live edits or history. Table changes retain separate undo/redo stacks with shared budgets of 32 MiB for edits and 16 MiB for history.

Budget covers text and conservatively estimated map/command overhead. Hard reject edits past delta cap, bounded history drops oldest undo automatically, edits matching original remove delta. Undo/redo atomic and budget safe. snapshot clones Arcs; jobs use immutable snapshot.

## filter.rs and bitmap.rs

`CompiledFilter::compile(Vec<Vec<Condition>>) -> Result<CompiledFilter>` takes OR groups of AND conditions. `Condition { columns: Vec<usize>, operator: Operator, value: String, case_sensitive: bool }` uses zero-based columns. Empty selection covers all cells. Any selected cell may match. `NotEquals` requires a present cell and excludes any equal cell. A missing column never supplies an empty string. `matches(&[String])` consumes the decoded values after edits.

`Operator::RecordContains` and `Operator::RecordRegex` require an empty column selection. `Operator::is_record()` and `CompiledFilter::needs_record()` identify this scope. `matches_record(table, record, fields, edited)` retains original CSV delimiters, quotes and embedded newlines, excluding the initial UTF-8 BOM and final line terminator. `matches_edited(table, fields)` uses the CSV export dialect. SQL uses comma CSV in declaration order. Detached `matches` uses canonical comma CSV for record predicates. Undo of the last edit restores original CSV spelling.

Cell operators are Contains, Regex, Equals, NotEquals, StartsWith, EndsWith, Less, LessOrEqual, Greater and GreaterOrEqual. Equality is textual. Numeric ordering compares signed decimal values exactly, with optional decimal point and signed 32-bit exponent. Nonnumeric cells fail numeric thresholds. Other ordering uses lexical comparison. Insensitive text uses Unicode lowercase. Regex uses Unicode case folding in the Rust regex engine. The plan admits 32 conditions, 8192 UTF-8 bytes per operand and 8 regexes. Each regex has a nesting limit of 64, program size limit of 1 MiB and DFA cache limit of 256 KiB. Unsupported patterns fail compilation.

`MatchBitmap` stores a contiguous prefix of original ordinals. `extend(flags)` appends nonzero matches, `get(row)` returns optional membership, `set(row, matched)` patches a published bit, `select(rank)` returns its zero-based original row. `rows()`, `count()` and `memory_bytes()` report coverage, matches and allocated storage. The 64 MiB structure budget covers 528,482,304 rows. A batch that would exceed this bound fails before advancing the prefix.

## sort.rs

`Order::prepare(&Arc<S>, &RwLock<SparseIndex>, SortSpec, pages, &JobControl, &Mutex<JobProgress>)` returns a shared immutable order after navigation completes. Use the same table and index throughout. The sort worker reports input rows in `rows` and emitted ordinals in `matches`. `SortOrigin` distinguishes dictionary enumeration, external merge and saved order reuse.

`SortSpec { keys, header }` takes one to eight distinct zero-based `SortKey` columns. Each key sets `direction` (Asc or Desc), `comparison` (Text or Number), `ignore_case` and `empty` (First or Last). Empty strings, absent cells and SQL NULL form one class independent of direction. Ascending numeric keys compare exact decimals before non-numeric text. Text uses UTF-8 lexical order with optional Unicode lowercase. Original RowId ascending breaks every remaining tie. CSV header mode omits physical row zero from the permutation. SQL always uses separate headings.

One cached constant, RLE or dictionary projection may use up to 96 normalized posting lists. Other keys use bounded runs with 2 to 24 merge inputs. Keys are limited to 32 MiB and optional native frames to 12 MiB. The primary order has a sealed directory of digests for 65,536-ordinal blocks. The reader retries a damaged SSD block on HDD. The optional checked page cache holds original payloads in sorted order and falls back to batched source reads. Requesting pages for a previously unmaterialized order can require another sort pass.

`View::project(order, table, index, delta, filter, control)` takes an optional completed `Mutex<SearchState>` from the same revision. It projects exact membership onto base ranks. `MatchBitmap::rank(end)` counts set bits strictly before a position. `View::revise(table, index, row, delta, matched, control)` returns a new view after one row change. Pass that row's current delta and the current exact decision when filtered. The old view stays immutable. For a different predicate or multiple revisions call `project` again on the existing order.

`View::visit(table, index, range, checkpoint, visit)` streams a half-open range of visible positions. The callback receives the original RowId and native record. Apply the same delta snapshot for display. On error discard the affected page. File generation, order keys, row bounds, block digests and page coordinates are checked before use.

## jobs.rs

CSV indexing and search use one sequential reader per operation and at most eight CPU workers. Each lane holds one block with a 256 KiB target, extended for a spanning record. The coordinator handles pause, cancellation, hashing and rate limits. Only ordered, validated blocks extend the sparse index. Search first evaluates source bytes, then recomputes edited rows using their absolute ordinals before counting or retaining matches. Export remains sequential.

`IoMode` Copy Eq enum Quiet, Balanced, Fast. `JobControl::new(mode:IoMode)->Self`, `cancel()`, `set_paused(bool)`, `set_mode(IoMode)`, `is_cancelled()->bool`, `is_paused()->bool`, `checkpoint(bytes:usize)->Result<()>`. Public functions accept `Arc<JobControl>`. Quiet 8MiB/s, Balanced 40MiB/s, Fast unlimited; checkpoint small batches with <=25ms cancellation latency while waiting.
`JobProgress { pub bytes:u64, pub rows:u64, pub matches:u64, pub done:bool, pub error:Option<String>, pub truncated:bool }` Default Clone. `SearchQuery { pub text:String, pub column:Option<usize>, pub case_sensitive:bool }` Clone. Empty query matches all; column None scans decoded cells; unicode insensitive matching semantics lowercase.
`SearchHit` re-exports `records::RowPosition` with the same fields and struct literal syntax.
`SearchState::default()` owns public `progress: JobProgress`, `origin: SearchOrigin`, `hits: Vec<SearchHit>` and `bitmap: MatchBitmap`. Use one fresh `Arc<Mutex<SearchState>>` per query. `max_hits` limits the legacy offset preview to at most 1,048,576 positions. `progress.truncated` refers only to the preview. The bitmap and `progress.matches` cover all published rows. A failed or cancelled search retains its published prefix with an explicit error.

With `max_hits = 0`, `SearchState::revise(row, matched)` patches a published row or supersedes the pending decision for an unscanned row. Re-evaluate the whole row with the applied predicate and the latest edits first. The desktop app restarts from a fresh snapshot if its 65,536 pending-row budget fills.
`run_index(source:Arc<Source>, index:Arc<RwLock<SparseIndex>>, control:Arc<JobControl>, progress:Arc<Mutex<JobProgress>>) -> Result<()>` continues a contiguous prefix or verifies a cached BLAKE3 digest in the worker. Both index and search can publish a complete map on EOF. Persistence failures preserve in-memory navigation.
`run_search(source:Arc<Source>, index:Arc<RwLock<SparseIndex>>, delta:DeltaSnapshot, query:impl Into<CompiledFilter>, max_hits:usize, control:Arc<JobControl>, state:Arc<Mutex<SearchState>>) -> Result<()>` synchronous body; updates index same pass, snapshot semantics.
`run_export(source:Arc<Source>, delta:DeltaSnapshot, query:Option<SearchQuery>, include_header:bool, destination:PathBuf, control:Arc<JobControl>, progress:Arc<Mutex<JobProgress>>) -> Result<()>` streaming export; preserve unchanged raw rows and their original newline exactly; filtered header always row0 iff include_header. New destination only; refuse existing target incl source/hardlink/symlink, sibling tempfile then no-clobber persist, cleanup on cancel/error. Changes encoded safely in original encoding; preserve UTF8 BOM exactly once. The worker publishes the final progress including errors.

`run_search` and `run_table_search` accept either `SearchQuery` or `CompiledFilter`. `run_table_search(source, delta, query, max_hits, control, state)` processes an indexed table through its cursor. `run_sql_export(table, delta, query, destination, control, progress)` writes one new CSV with declaration headings in the selected source encoding. Both use a table-local snapshot and the same predicate. Progress counts rows and payload bytes. Filtered export scans all matching rows.

`run_filtered_export` and `run_filtered_sql_export` use the corresponding export signatures with `Option<CompiledFilter>`. They evaluate the full current snapshot independently of bitmap progress or preview limits.

`SearchOrigin` reports `HotMask`, `Mask`, `Columns`, `Rows` or `Source`. Persistent searches try a validated query mask first. Cell plans prefer projected columns. Record plans use packed rows when available. Dictionaries, Bloom filters and inverted lists supply necessary conditions only. Exact predicates evaluate remaining rows before a mask is captured. `NotEquals` operates on exact cell results only. Invalid selected blocks fall back to their original groups. Masks use the versioned table and predicate key and capture source decisions before edits. Capture is optional and bounded to 80 MiB. Replay replaces each touched row with its whole edited predicate result before applying later live decisions. `SparseIndex::new` retains transient CSV behavior.

`run_sorted_export(SortedExport { table, index, order, delta, filter }, destination, control, progress)` merges the snapshot into the same base order and evaluates the optional applied predicate independently of search progress. It preserves untouched CSV payloads, keeps a file BOM at byte zero, and separates an unterminated original last record if another selected row follows it. A CSV header or SQL declaration is emitted once. Publication uses the existing no-clobber export path.

## GUI
`src/app/sort.rs` tracks filter generations and delta revisions. The grid applies only a current view. An active sorted filter waits for complete search results. The header stays separate from sorted data. Reset restores original ordering without changing the filter or edits. The sort worker uses the normal job claim and pauses for foreground pages.

Page loading and whole-row edit validation are generic over `RecordSource`. A table switch discards the old page, filter and search results. The active table owns the displayed edit buffer. The unsaved changes prompt covers the entire dump.

`src/app.rs` owns the current source, page, jobs and edits. The foreground worker decodes up to 128 visible rows per page, seeking via sparse CSV anchors or SQL ordinals. The grid selects ordinals from the bitmap without retaining offsets for all matches. Applying a valid draft replaces the result generation. Invalid patterns preserve the last applied predicate. Edits, undo and redo update membership by original row, including when the filtered view is hidden. The GUI displays 12 columns at a time with 180-character cell previews. Page offsets use `u64`. The editor limits the cell to 1 MiB and validates the whole record before committing a change.

Cache folder and quota choices apply to subsequent opens in this session. Switching SQL tables cancels the previous builder. The default mode is `Balanced`. A replacement background job waits for the previous worker to exit after cancellation. Opening another document drops pending requests for the old one. A restored navigation map is independent of unsaved edits. Search uses a launch snapshot plus live row revisions. Export uses the applied predicate and a fixed snapshot taken when the destination is accepted. Opening a document or closing the window prompts before discarding edits.
