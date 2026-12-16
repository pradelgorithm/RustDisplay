//! Read-only search for Ridge code-length histograms and literal decoder data.
//! Offsets are relative to the supplied file. No platform loader or USB access.
use dockcap::displaylink::video::decoder_configuration;
use dockcap_codec::RidgeProfile;
use serde::Serialize;
use std::{error::Error, fs::File, io::Read, path::Path};

const LIMIT: u64 = 64 * 1024 * 1024;
const MAX_OFFSETS: usize = 8;
const USAGE: &str = "usage: codec_scan FILE (up to 64 MiB, preferably a thin image)";

#[derive(Serialize)]
struct Finding {
    signature: String,
    bytes: usize,
    matches: usize,
    first_file_offsets: Vec<String>,
}

fn search(data: &[u8], signature: String, pattern: &[u8]) -> Finding {
    let mut matches = 0;
    let mut first_file_offsets = Vec::new();
    for (offset, window) in data.windows(pattern.len()).enumerate() {
        if window == pattern {
            matches += 1;
            if matches <= MAX_OFFSETS {
                first_file_offsets.push(format!("{offset:#x}"));
            }
        }
    }
    Finding {
        signature,
        bytes: pattern.len(),
        matches,
        first_file_offsets,
    }
}

// One count per bit length starting at length 1. The last magnitude category
// omits its terminating zero. Extent trees instead close two bounded intervals.
fn lengths(categories: u32, extent: bool) -> Vec<u16> {
    let mut counts = vec![1];
    for k in 1..=categories {
        counts.extend([0, 1 << k]);
    }
    let terminal = 1 << (categories + 1);
    if extent {
        counts.extend([terminal - 1, 2]);
    } else {
        counts.push(terminal);
    }
    counts
}

// Independent canonical expansion. A populated length stores the exclusive
// code limit and the subtraction needed to map a code to its symbol ordinal.
fn expand(counts: &[u16]) -> [u32; 47] {
    let mut words = [0; 47];
    let (mut end, mut symbols) = (0, 0);
    for (i, &count) in counts.iter().enumerate() {
        end = end * 2 + u32::from(count);
        symbols += u32::from(count);
        if i > 0 && count != 0 {
            words[i - 1] = end;
            words[24 + i - 1] = end - symbols;
        }
    }
    words
}

fn scan(data: &[u8]) -> Result<Vec<Finding>, Box<dyn Error>> {
    let config = decoder_configuration(RidgeProfile::Balanced, 64, 16, &[0; 14])?;
    let mut findings = Vec::new();
    for (index, categories) in [8, 9, 9, 3, 6].into_iter().enumerate() {
        let counts = lengths(categories, index >= 3);
        let expanded: Vec<_> = expand(&counts)
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        // Skip the 26-byte arm header and each table's 8-byte record prefix.
        let start = 26 + index * 196 + 8;
        if config.get(start..start + 188) != Some(expanded.as_slice()) {
            return Err(format!("canonical expansion disagrees with decoder table {index}").into());
        }
        let compact: Vec<_> = counts.into_iter().flat_map(u16::to_le_bytes).collect();
        findings.push(search(data, format!("table_{index}_counts_le16"), &compact));
        findings.push(search(
            data,
            format!("table_{index}_payload_le32"),
            &expanded,
        ));
    }
    // Hypotheses only. No decoder configuration is produced for these.
    for maximum in [11, 12] {
        let compact: Vec<_> = lengths(maximum - 1, false)
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        findings.push(search(
            data,
            format!("candidate_magnitude_{maximum}_counts_le16"),
            &compact,
        ));
    }
    for profile in RidgeProfile::ALL {
        let words: Vec<_> = profile
            .decoder_words()
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        findings.push(search(data, format!("{profile}_quantizer_le16"), &words));
    }
    Ok(findings)
}

fn read_input(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    let metadata = path.metadata()?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return Err(USAGE.into());
    }
    let mut data = Vec::new();
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(USAGE.into());
    }
    Ok(data)
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or(USAGE)?;
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    if path == "-h" || path == "--help" {
        println!("{USAGE}");
        return Ok(());
    }
    let data = read_input(Path::new(&path))?;
    let findings = scan(&data)?;
    let report = serde_json::json!({
        "scope": "Exact byte matches only. Runtime selection and receiver support are unknown.",
        "file_bytes": data.len(),
        "findings": findings,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_expanded_forms_are_distinct() {
        let config = decoder_configuration(RidgeProfile::Balanced, 64, 16, &[0; 14]).unwrap();
        for f in scan(&config).unwrap() {
            let expected = match f.signature.as_str() {
                "table_1_payload_le32" | "table_2_payload_le32" => 2,
                "balanced_quantizer_le16" => 1,
                s if s.ends_with("_payload_le32") => 1,
                _ => 0,
            };
            assert_eq!(f.matches, expected, "{}", f.signature);
        }
    }

    #[test]
    fn complete_histogram_required_even_for_unaligned_matches() {
        let mut data = vec![0xff];
        for count in [1u16, 0, 2, 0, 4, 0, 8, 15, 2] {
            data.extend(count.to_le_bytes());
        }
        let found: Vec<_> = scan(&data)
            .unwrap()
            .into_iter()
            .filter(|f| f.matches > 0)
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].signature, "table_3_counts_le16");
        assert_eq!(found[0].first_file_offsets, ["0x1"]);
        data.pop();
        assert!(scan(&data).unwrap().iter().all(|f| f.matches == 0));
    }

    #[test]
    fn overlapping_matches_are_counted_but_output_is_bounded() {
        let result = search(&[1; 32], "test".into(), &[1, 1]);
        assert_eq!(result.matches, 31);
        assert_eq!(result.first_file_offsets.len(), MAX_OFFSETS);
    }
}
