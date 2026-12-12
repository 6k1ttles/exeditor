//! Generate deterministic, streaming CSV fixtures for navigation benchmarks.
use anyhow::{bail, ensure, Context, Result};
use exeditor::{csv::encode_record, storage::CsvOptions};
use std::io::{BufWriter, Write};
use std::path::Path;

const HEADER: &[u8] = b"id,name,status,date,amount,description\n";
const REPEATED: &[u8] = b"100001,Alpine systems,active,2026-10-30,12345.67,distributed data platform and storage service\n";

fn mixed(id: u64, seed: &mut u64) -> [String; 6] {
    // A fixed seed keeps the mix and file size identical across platforms.
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let sample = *seed >> 16;
    let names = ["Ирина", "Антон", "Олег", "Софья", "Лейла", "Алексей"];
    let cities = ["Казань", "Омск", "Калуга", "Тюмень", "Иркутск"];
    let statuses = ["active", "pending", "closed", "shipped"];
    let mut notes = format!("Заказ {id}, {}", cities[(sample % 5) as usize]);
    if sample.is_multiple_of(7) {
        notes.push_str("\r\nПроверить адрес \"до отправки\"");
    }
    for _ in 0..(sample >> 8) % 6 {
        notes.push_str(" · доставка со склада");
    }
    [
        id.to_string(),
        names[((sample >> 16) % 6) as usize].into(),
        statuses[((sample >> 20) % 4) as usize].into(),
        format!("2026-{:02}-{:02}", 1 + (sample >> 12) % 12, 1 + sample % 28),
        format!("{}.{:02}", sample % 100_000, (sample >> 24) % 100),
        notes,
    ]
}

fn generate(writer: &mut impl Write, mode: &str, rows: u64) -> Result<()> {
    writer.write_all(HEADER)?;
    match mode {
        "repeat" => {
            let block = REPEATED.repeat(8192);
            for _ in 0..rows / 8192 {
                writer.write_all(&block)?;
            }
            writer.write_all(&block[..(rows % 8192) as usize * REPEATED.len()])?;
        }
        "mixed" => {
            let mut seed = 42;
            let options = CsvOptions::default();
            for id in 1..=rows {
                writer.write_all(&encode_record(&mixed(id, &mut seed), &options)?)?;
                writer.write_all(b"\n")?;
            }
        }
        _ => bail!("expected repeat or mixed"),
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        args.len() == 3,
        "usage: generate_csv PATH repeat|mixed DATA_ROWS"
    );
    let path = Path::new(&args[0]);
    ensure!(!path.try_exists()?, "destination already exists");
    let rows = args[2].to_str().context("invalid row count")?.parse()?;
    let parent = path.parent().context("invalid destination")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::with_capacity(1024 * 1024, temp.as_file_mut());
        generate(&mut writer, args[1].to_str().context("invalid mode")?, rows)?;
        writer.flush()?;
    }
    let file = temp.persist_noclobber(path)?;
    println!("data_rows={rows} file_bytes={}", file.metadata()?.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_reader_recovers_generated_fields() {
        let mut bytes = Vec::new();
        generate(&mut bytes, "mixed", 10_000).unwrap();
        let mut reader = csv::Reader::from_reader(bytes.as_slice());
        let mut seed = 42;
        let mut count = 0;
        for result in reader.records() {
            count += 1;
            assert!(result.unwrap().iter().eq(mixed(count, &mut seed).iter()));
        }
        assert_eq!(count, 10_000);
    }
}
