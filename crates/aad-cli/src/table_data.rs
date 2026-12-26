//! Local file boundary for exporting and reconciling a table collection.
use clap::Subcommand;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};

mod workbook;

type Result<T, E = String> = std::result::Result<T, E>;
type Record = BTreeMap<String, String>;
const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_DIFFERENCES: usize = 100;

#[derive(Subcommand)]
pub enum TableCommand {
    /// Traverse one Chromium table, optionally export CSV and reconcile it in this run.
    Collect(CollectArgs),
    #[command(flatten)]
    Csv(CsvCommand),
}

#[derive(Subcommand)]
pub enum CsvCommand {
    /// Write a collection, local XLSX range, or live Windows Excel range to a new CSV.
    Export {
        #[arg(
            long,
            required_unless_present_any = ["workbook", "excel_window"],
            conflicts_with_all = ["workbook", "excel_window", "sheet", "range"]
        )]
        input: Option<PathBuf>,
        #[arg(long, requires_all = ["sheet","range"], conflicts_with = "excel_window")]
        workbook: Option<PathBuf>,
        /// HWND of the open desktop Excel workbook window (decimal or 0x hex).
        #[arg(long, value_parser = excel_hwnd, requires_all = ["book_name","sheet","range"])]
        excel_window: Option<u64>,
        /// Exact workbook Name from the selected live Excel window.
        #[arg(long, requires = "excel_window")]
        book_name: Option<String>,
        #[arg(long)]
        sheet: Option<String>,
        #[arg(long)]
        range: Option<String>,
        #[arg(long)]
        output: PathBuf,
    },
    /// Compare a complete collection to an expected CSV, by stable row key.
    Compare {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        csv: PathBuf,
        /// Compare this column numerically and return both totals. Repeatable.
        #[arg(long, value_name = "COLUMN")]
        decimal: Vec<String>,
    },
}

fn excel_hwnd(raw: &str) -> Result<u64> {
    let raw = raw.strip_prefix("hwnd:").unwrap_or(raw);
    raw.strip_prefix("0x")
        .map_or_else(|| raw.parse(), |n| u64::from_str_radix(n, 16))
        .ok()
        .filter(|&n| n != 0 && n <= u64::from(u32::MAX))
        .ok_or_else(|| "expected a nonzero Windows HWND in decimal or hex".into())
}

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("page").required(true).args(["resource_id","url"])))]
pub struct CollectArgs {
    /// JSON collection spec containing table, columns, row_key and traversal.
    #[arg(long)]
    spec: PathBuf,
    /// Exact URL of one already open main frame.
    #[arg(long)]
    url: Option<String>,
    /// Exact Chromium resource id (also supports frames).
    #[arg(long)]
    resource_id: Option<String>,
    #[arg(long,default_value_t=9222,value_parser=clap::value_parser!(u16).range(1..))]
    browser_port: u16,
    /// Grant input for the observed pagination buttons or scroll container.
    #[arg(long)]
    allow_input: bool,
    /// New CSV file to create for a complete result.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Expected CSV file to reconcile against.
    #[arg(long)]
    compare_csv: Option<PathBuf>,
    #[arg(long, requires = "compare_csv", value_name = "COLUMN")]
    decimal: Vec<String>,
    /// Collection deadline in milliseconds (1..120000). Does not raise the page limit.
    #[arg(long,default_value_t=aad_control::MAX_TIMEOUT_MS,value_parser=clap::value_parser!(u64).range(1..=aad_control::MAX_COLLECTION_TIMEOUT_MS))]
    timeout_ms: u64,
}

#[derive(Deserialize)]
struct Dataset {
    complete: bool,
    scope: Option<String>,
    columns: Vec<String>,
    row_key: String,
    row_count: usize,
    expected_rows: Option<usize>,
    records: Vec<Record>,
}

fn read_local(path: &Path) -> Result<Vec<u8>> {
    let metadata = path
        .symlink_metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !metadata.is_file() || metadata.len() > MAX_FILE {
        return Err("input must be a regular file of at most 16 MiB".into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected a regular input file".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE {
        return Err("input exceeded 16 MiB".into());
    }
    Ok(bytes)
}

impl Dataset {
    fn load(path: &Path) -> Result<Self> {
        let bytes = read_local(path)?;
        let data: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid collection: {e}"))?;
        Self::validated(data)
    }

    fn validated(data: Self) -> Result<Self> {
        if !data.complete {
            return Err("collection is incomplete".into());
        }
        if data.scope.as_deref() == Some("pagination_from_current_page")
            && data.expected_rows.is_none()
        {
            return Err(
                "paginated collection has no first-page witness or expected row total".into(),
            );
        }
        if data.row_count != data.records.len()
            || data.expected_rows.is_some_and(|n| n != data.row_count)
            || data.row_count > 10_000
        {
            return Err("invalid collection row count".into());
        }
        let names: BTreeSet<_> = data.columns.iter().collect();
        if !(1..=32).contains(&names.len())
            || names.len() != data.columns.len()
            || !names.contains(&data.row_key)
            || names.iter().any(|s| s.trim().is_empty() || s.len() > 256)
        {
            return Err("invalid collection columns or row_key".into());
        }
        if data
            .records
            .iter()
            .any(|r| r.len() != names.len() || !r.keys().all(|k| names.contains(k)))
        {
            return Err("every record must contain exactly the selected string columns".into());
        }
        index(&data.records, &data.row_key)?;
        Ok(data)
    }
}

fn index<'a>(rows: &'a [Record], key: &str) -> Result<BTreeMap<&'a str, &'a Record>> {
    let mut keyed = BTreeMap::new();
    for row in rows {
        let id = row
            .get(key)
            .filter(|s| !s.trim().is_empty())
            .ok_or("empty row key")?;
        if keyed.insert(id.as_str(), row).is_some() {
            return Err(format!("duplicate row key {id:?}"));
        }
    }
    Ok(keyed)
}

fn write_csv(
    path: &Path,
    rows: impl FnOnce(&mut csv::Writer<&mut std::fs::File>) -> Result<()>,
) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    {
        let mut writer = csv::WriterBuilder::new()
            .terminator(csv::Terminator::CRLF)
            .from_writer(tmp.as_file_mut());
        rows(&mut writer)?;
        writer.flush().map_err(|e| e.to_string())?;
    }
    tmp.persist_noclobber(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    Ok(())
}

fn export(data: &Dataset, path: &Path) -> Result<Value> {
    write_csv(path, |writer| {
        writer
            .write_record(&data.columns)
            .map_err(|e| e.to_string())?;
        for row in &data.records {
            writer
                .write_record(data.columns.iter().map(|c| &row[c]))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })?;
    Ok(json!({"output":path,"rows":data.row_count,"columns":data.columns}))
}

fn read_csv(path: &Path, columns: &[String]) -> Result<Vec<Record>> {
    let bytes = read_local(path)?;
    let mut reader = csv::ReaderBuilder::new().from_reader(bytes.as_slice());
    let header = reader.headers().map_err(|e| e.to_string())?.clone();
    if header.len() != columns.len()
        || header.iter().collect::<BTreeSet<_>>() != columns.iter().map(String::as_str).collect()
    {
        return Err("CSV header must contain each selected column exactly once".into());
    }
    let mut rows = Vec::new();
    for record in reader.records() {
        if rows.len() >= 10_000 {
            return Err("CSV exceeds 10000 rows".into());
        }
        let record = record.map_err(|e| e.to_string())?;
        rows.push(
            header
                .iter()
                .zip(record.iter())
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        );
    }
    Ok(rows)
}

/// Canonical signed base-ten number with up to 18 fractional places.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Decimal {
    units: i128,
    scale: u32,
}

impl Decimal {
    fn new(mut units: i128, mut scale: u32) -> Self {
        while scale > 0 && units % 10 == 0 {
            units /= 10;
            scale -= 1;
        }
        Self { units, scale }
    }
    fn parse(s: &str) -> Result<Self> {
        let raw = s.strip_prefix(['-', '+']).unwrap_or(s);
        let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
        if whole.is_empty()
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
            || fraction.len() > 18
            || (raw.contains('.') && fraction.is_empty())
        {
            return Err(
                "expected a signed base-ten decimal with up to 18 fractional places".into(),
            );
        }
        let digits = format!(
            "{}{whole}{fraction}",
            if s.starts_with('-') { "-" } else { "" }
        );
        let units = digits.parse().map_err(|_| "decimal is out of range")?;
        Ok(Self::new(units, fraction.len() as u32))
    }
    fn add(self, other: Self) -> Result<Self> {
        let scale = self.scale.max(other.scale);
        let align = |d: Self| {
            d.units
                .checked_mul(10i128.pow(scale - d.scale))
                .ok_or("decimal total is out of range")
        };
        Ok(Self::new(
            align(self)?
                .checked_add(align(other)?)
                .ok_or("decimal total is out of range")?,
            scale,
        ))
    }
    fn plain(self) -> String {
        if self.scale == 0 {
            return self.units.to_string();
        }
        let scale = self.scale as usize;
        let digits = format!("{:0width$}", self.units.unsigned_abs(), width = scale + 1);
        let (whole, part) = digits.split_at(digits.len() - scale);
        format!("{}{whole}.{part}", if self.units < 0 { "-" } else { "" })
    }
}

fn total(rows: &[Record], column: &str) -> Result<String> {
    rows.iter()
        .try_fold(Decimal::default(), |sum, r| {
            sum.add(Decimal::parse(&r[column])?)
        })
        .map(Decimal::plain)
        .map_err(|e| format!("column {column:?}: {e}"))
}

fn compare(
    columns: &[String],
    row_key: &str,
    expected_rows: &[Record],
    actual_rows: &[Record],
    decimal: &[String],
) -> Result<Value> {
    let numeric: BTreeSet<_> = decimal.iter().collect();
    if numeric.len() != decimal.len()
        || decimal
            .iter()
            .any(|column| column == row_key || !columns.contains(column))
    {
        return Err("decimal columns must be distinct selected non-key columns".into());
    }
    let expected = index(expected_rows, row_key)?;
    let actual = index(actual_rows, row_key)?;
    let mut totals = BTreeMap::new();
    for column in decimal {
        totals.insert(
            column,
            json!({"actual":total(actual_rows,column)?,"expected":total(expected_rows,column)?}),
        );
    }
    let mut differences = Vec::new();
    let mut difference_count = 0;
    let mut report = |difference: Value| {
        difference_count += 1;
        if differences.len() < MAX_DIFFERENCES {
            differences.push(difference);
        }
    };
    for key in actual
        .keys()
        .chain(expected.keys())
        .copied()
        .collect::<BTreeSet<_>>()
    {
        match (actual.get(key), expected.get(key)) {
            (Some(row), None) => report(json!({"kind":"unexpected","key":key,"actual":row})),
            (None, Some(row)) => report(json!({"kind":"missing","key":key,"expected":row})),
            (Some(a), Some(b)) => {
                for column in columns {
                    let equal = if numeric.contains(column) {
                        Decimal::parse(&a[column])? == Decimal::parse(&b[column])?
                    } else {
                        a[column] == b[column]
                    };
                    if !equal {
                        report(
                            json!({"kind":"changed","key":key,"column":column,"actual":a[column],"expected":b[column]}),
                        );
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    Ok(
        json!({"matches":difference_count==0,"row_key":row_key,"actual_rows":actual.len(),"expected_rows":expected.len(),
        "difference_count":difference_count,"differences":differences,"differences_truncated":difference_count>differences.len(),"totals":totals}),
    )
}

pub(crate) fn compare_download(collection: &Path, csv: &Path, decimal: &[String]) -> Result<Value> {
    let expected = Dataset::load(collection)?;
    let actual = read_csv(csv, &expected.columns)?;
    compare(
        &expected.columns,
        &expected.row_key,
        &expected.records,
        &actual,
        decimal,
    )
}

pub fn collect(args: &CollectArgs) -> Result<Value, Value> {
    use aad_control::{
        browser::{BrowserBackend, PROVIDER},
        table::Collection,
        Operation, Policy, Request, Session,
    };
    if !args.allow_input {
        return Err("table collection requires --allow-input".into());
    }
    let spec: Collection = serde_json::from_slice(&read_local(&args.spec)?)
        .map_err(|e| format!("invalid table spec: {e}"))?;
    let expected = args
        .compare_csv
        .as_deref()
        .map(|file| read_csv(file, &spec.columns))
        .transpose()?;
    if let Some(output) = &args.output {
        match output.symlink_metadata() {
            Ok(_) => return Err(format!("output already exists: {}", output.display()).into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string().into()),
        }
    }
    let session = Session::new(
        vec![std::sync::Arc::new(BrowserBackend::new(args.browser_port))],
        Policy {
            allow_input: true,
            execution: crate::execution::floor(None),
            ..Default::default()
        },
    );
    let request = |operation| {
        let mut req = Request::new(Some(session.id().into()), operation);
        req.timeout_ms = args.timeout_ms.min(req.operation.max_timeout_ms());
        let result = session.execute(&req);
        result.data.ok_or_else(|| result.error.unwrap_or_default())
    };
    let listed = request(Operation::Targets {
        provider: Some(PROVIDER.into()),
    })?;
    if let Some(failure) = listed["unavailable"].get(PROVIDER) {
        return Err(format!("Chromium discovery failed: {failure}").into());
    }
    let matches: Vec<_> = listed["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| match &args.resource_id {
            Some(id) => r["resource_id"].as_str() == Some(id),
            None => {
                r["metadata"]["main_frame"] == true
                    && r["metadata"]["url"].as_str() == args.url.as_deref()
            }
        })
        .collect();
    let [page] = matches.as_slice() else {
        return Err(format!("expected one Chromium resource, found {}", matches.len()).into());
    };
    let resource_id = page["resource_id"]
        .as_str()
        .ok_or("resource id missing")?
        .to_owned();
    let mut result = request(Operation::CollectTable {
        resource_id,
        spec: Box::new(spec),
    })?;
    if result["complete"] != true || (args.output.is_none() && expected.is_none()) {
        return Ok(result);
    }
    let data = Dataset::validated(
        serde_json::from_value(result.clone())
            .map_err(|e| format!("invalid collection for CSV: {e}"))?,
    )?;
    if let Some(expected) = expected {
        let comparison = compare(
            &data.columns,
            &data.row_key,
            &expected,
            &data.records,
            &args.decimal,
        )?;
        result["matches"] = comparison["matches"].clone();
        result["comparison"] = comparison;
    }
    if let Some(path) = &args.output {
        result["export"] = export(&data, path)?;
    }
    Ok(result)
}

pub fn csv(command: &CsvCommand) -> Result<Value> {
    match command {
        CsvCommand::Export {
            input,
            workbook,
            excel_window,
            book_name,
            sheet,
            range,
            output,
        } => match (input, workbook, excel_window, book_name, sheet, range) {
            (Some(input), None, None, None, None, None) => export(&Dataset::load(input)?, output),
            (None, Some(book), None, None, Some(sheet), Some(range)) => {
                workbook::export(book, sheet, range, output)
            }
            (None, None, Some(hwnd), Some(book), Some(sheet), Some(range)) => {
                workbook::export_live(*hwnd, book, sheet, range, output)
            }
            _ => Err("choose exactly one collection, workbook or live Excel window source".into()),
        },
        CsvCommand::Compare {
            input,
            csv,
            decimal,
        } => {
            let data = Dataset::load(input)?;
            let expected = read_csv(csv, &data.columns)?;
            compare(
                &data.columns,
                &data.row_key,
                &expected,
                &data.records,
                decimal,
            )
        }
    }
}

pub fn outcome(result: Result<Value, impl Into<Value>>) -> (Value, u8) {
    use crate::{failure, EXIT_FAILED, EXIT_OK};
    match result {
        Ok(value) if value["complete"] == false || value["matches"] == false => {
            (value, EXIT_FAILED)
        }
        Ok(value) => (value, EXIT_OK),
        Err(error) => {
            let mut error = error.into();
            // Keep the original code and metadata under cause. Surface its
            // details once, at the same path as control and MCP.
            let details = error
                .as_object_mut()
                .and_then(|fields| fields.remove("details"));
            let message = error
                .as_str()
                .or_else(|| error["message"].as_str())
                .unwrap_or("table request failed");
            let extra = error.is_object().then(|| {
                json!({
                    "cause":error, "effect":error["effect"], "details":details
                })
            });
            (failure("CLI.TABLE_ERROR", message, extra), EXIT_FAILED)
        }
    }
}

#[test]
fn control_details_are_structured_and_only_emitted_once() {
    let inner = aad_control::error("CONTROL.AMBIGUOUS", "two grids matched")
        .with_detail(
            "candidates",
            json!([{"name":"Ledger A"},{"name":"Ledger B"}]),
        )
        .to_json();
    let (report, code) = outcome(Err(inner));
    assert_eq!(code, crate::EXIT_FAILED);
    assert_eq!(report["error"]["cause"]["code"], "CONTROL.AMBIGUOUS");
    assert_eq!(
        report["error"]["details"]["candidates"][0]["name"],
        "Ledger A"
    );
    assert_eq!(report.to_string().matches("Ledger A").count(), 1);
}
