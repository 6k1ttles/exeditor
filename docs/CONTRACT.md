# Internal API contract

Fallible operations return `anyhow::Result`. Rows and byte offsets use `u64`, columns use `usize`. Row 0 includes the header when present. The GUI treats headers as a view option. One background worker runs indexing, search or export. A separate worker opens the source and reads pages. The GUI never accesses mapped bytes.

## records.rs

A `RecordSource` represents one table with its own index and `DeltaBuffer`. Its `cursor` method creates an independent `RecordCursor`. Read at a known locator with `read_at(offset)` and continue at `next_offset` until `None`. `end_offset()` is the terminal locator. Call `validate()` before using a session.

`Record<B = Vec<u8>>` carries `offset`, `next_offset` and the encoded payload `bytes`. `RecordRef<'_>` borrows the payload until the cursor advances. `RowPosition { row, offset }` pairs a stable original ordinal with a locator. Filtering and sorting preserve this identity within the table. `decode` reads original cells, `fields_with_edits` applies a snapshot by ordinal, and `validate_fields` checks a complete proposed edit.

## storage.rs / csv.rs / index.rs
`Encoding` Copy enum Utf8, Windows1251. `CsvOptions { delimiter: u8, encoding: Encoding, max_record_bytes: usize }` Clone + Default (comma, UTF8, 8 MiB).
`Source::open(path: &Path, options: CsvOptions) -> Result<Arc<Source>>`; fields `pub path: PathBuf, pub len: u64, pub options: CsvOptions`. `Source::reader(self: &Arc<Self>) -> Reader`. Open metadata only, zero full scan. Source::validate() checks source hasn't changed.
`Reader::next_record(&mut self, offset: u64) -> Result<Option<Record>>`; `Record { pub offset: u64, pub next_offset: u64, pub bytes: Vec<u8> }` bytes excludes LF/CRLF, next_offset includes newline. Windowed memmap2 at most 8 MiB per Reader, records limited by options.max_record_bytes, SIMD memchr for boundaries respecting escaped quotes and multiline CSV.
`csv::decode_record(bytes: &[u8], options: &CsvOptions) -> Result<Vec<String>>` strict validation and field count cap 4096. `csv::encode_record(fields: &[String], options: &CsvOptions) -> Result<Vec<u8>>` no final newline. Encode errors for values not representable in selected encoding.
`SparseIndex::new(max_entries: usize)`, `observe(row: u64, offset: u64, next_offset: u64)`, `finish()`, `anchor(row:u64)->(u64,u64)`; getters `rows()->u64`, `scanned_bytes()->u64`, `complete()->bool`, `memory_bytes()->usize`, `stride()->u64`. Rows contiguous observed from 0. Initial stride 256; doubles by compacting when capacity reached. Shared type Arc<RwLock<SparseIndex>>. observe idempotent when repeated prefix scans. Index entries refer to logical CSV records, including quoted multiline fields.

`SparseIndex::new(max_entries)` creates a transient index. `SparseIndex::open(&Source)` opts into [rows.nav](ARCHITECTURE.md) with at most 8,388,608 offsets. `navigation()` reports `MemoryOnly`, `Pending`, `NativeHit`, `DigestHit`, `Saved` or `Unavailable`. Call `needs_index_job()` after preview. A validated native hit skips the scan. A short file may already be complete but still require a worker to publish the map. Only complete maps may be restored. `memory_bytes()` counts allocated offset capacity.

## delta.rs
`pub type Cell = (u64,usize); pub type DeltaSnapshot = BTreeMap<Cell, Arc<str>>;`
`DeltaBuffer::new(max_bytes: usize, history_bytes: usize)`, `set(row:u64,col:usize,original:&str,value:String)->Result<()>`, `get(row:u64,col:usize)->Option<&str>`, `undo()->bool`, `redo()->bool`, `snapshot()->DeltaSnapshot`, `len()->usize`, `is_empty()->bool`, `memory_bytes()->usize`, `history_bytes()->usize`, `can_undo()->bool`, `can_redo()->bool`, `revision()->u64`.
Budget covers text and conservatively estimated map/command overhead. Hard reject edits past delta cap, bounded history drops oldest undo automatically, edits matching original remove delta. Undo/redo atomic and budget safe. snapshot clones Arcs; jobs use immutable snapshot.

## jobs.rs

Indexing and search use one sequential reader per operation and at most eight CPU workers. Each lane holds one block with a 256 KiB target, extended for a spanning record. The coordinator handles pause, cancellation, hashing and rate limits. Only ordered, validated blocks extend the sparse index. Search first evaluates source bytes, then recomputes edited rows using their absolute ordinals before counting or retaining matches. Export remains sequential.

`IoMode` Copy Eq enum Quiet, Balanced, Fast. `JobControl::new(mode:IoMode)->Self`, `cancel()`, `set_paused(bool)`, `set_mode(IoMode)`, `is_cancelled()->bool`, `is_paused()->bool`, `checkpoint(bytes:usize)->Result<()>`. Public functions accept `Arc<JobControl>`. Quiet 8MiB/s, Balanced 40MiB/s, Fast unlimited; checkpoint small batches with <=25ms cancellation latency while waiting.
`JobProgress { pub bytes:u64, pub rows:u64, pub matches:u64, pub done:bool, pub error:Option<String>, pub truncated:bool }` Default Clone. `SearchQuery { pub text:String, pub column:Option<usize>, pub case_sensitive:bool }` Clone. Empty query matches all; column None scans decoded cells; unicode insensitive matching semantics lowercase.
`SearchHit` re-exports `records::RowPosition` with the same fields and struct literal syntax.
`SearchState { pub progress:JobProgress, pub hits:Vec<SearchHit> }` Default, shared Arc<Mutex<SearchState>>. Hard hit cap argument. Count total matches even after cap; progress.truncated true. Filter UI explicitly limited, export filtered rescans all results (no cap).
`run_index(source:Arc<Source>, index:Arc<RwLock<SparseIndex>>, control:Arc<JobControl>, progress:Arc<Mutex<JobProgress>>) -> Result<()>` continues a contiguous prefix or verifies a cached BLAKE3 digest in the worker. Both index and search can publish a complete map on EOF. Persistence failures preserve in-memory navigation.
`run_search(source:Arc<Source>, index:Arc<RwLock<SparseIndex>>, delta:DeltaSnapshot, query:SearchQuery, max_hits:usize, control:Arc<JobControl>, state:Arc<Mutex<SearchState>>) -> Result<()>` synchronous body; updates index same pass, snapshot semantics.
`run_export(source:Arc<Source>, delta:DeltaSnapshot, query:Option<SearchQuery>, include_header:bool, destination:PathBuf, control:Arc<JobControl>, progress:Arc<Mutex<JobProgress>>) -> Result<()>` streaming export; preserve unchanged raw rows and their original newline exactly; filtered header always row0 iff include_header. New destination only; refuse existing target incl source/hardlink/symlink, sibling tempfile then no-clobber persist, cleanup on cancel/error. Changes encoded safely in original encoding; preserve UTF8 BOM exactly once. The worker publishes the final progress including errors.

## GUI
Page loading and whole-row edit validation are generic over `RecordSource`. The current application opens CSV sources.

`src/app.rs` owns the current source, page, jobs and edits. The foreground worker reads at most 128 rows for a page. The GUI displays 12 columns at a time with 180-character cell previews. Page offsets use `u64`. The editor limits the cell to 1 MiB and validates the whole record before committing a change.

The default mode is `Balanced`. A replacement background job waits for the previous worker to exit after cancellation. Opening another document drops pending requests for the old one. A restored navigation map is independent of unsaved edits. Search and export use an immutable snapshot taken at launch. Opening a document or closing the window prompts before discarding edits.
