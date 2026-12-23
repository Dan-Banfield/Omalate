use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

const DET_URL: &str =
    "https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_det_onnx/resolve/main/inference.onnx";
const REC_URL: &str =
    "https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_rec_onnx/resolve/main/inference.onnx";
const REC_YML_URL: &str =
    "https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_rec_onnx/resolve/main/inference.yml";

const DET_FILENAME: &str = "PP-OCRv5_mobile_det.onnx";
const REC_FILENAME: &str = "PP-OCRv5_mobile_rec.onnx";
const DICT_FILENAME: &str = "ppocrv5_dict.txt";

#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub det_model: PathBuf,
    pub rec_model: PathBuf,
    pub dict_file: PathBuf,
}

impl ModelPaths {
    pub fn models_dir() -> Result<PathBuf> {
        let base = dirs::data_local_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
            .ok_or_else(|| anyhow!("could not determine local data directory"))?;
        Ok(base.join("omalate").join("models"))
    }

    pub fn default_paths() -> Result<Self> {
        let dir = Self::models_dir()?;
        Ok(Self {
            det_model: dir.join(DET_FILENAME),
            rec_model: dir.join(REC_FILENAME),
            dict_file: dir.join(DICT_FILENAME),
        })
    }
}

fn file_non_empty(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

pub fn ensure_models(force: bool, mut on_progress: impl FnMut(&str)) -> Result<ModelPaths> {
    let paths = ModelPaths::default_paths()?;
    let dir = paths
        .det_model
        .parent()
        .ok_or_else(|| anyhow!("invalid model directory"))?;
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create model directory {}", dir.display()))?;

    if force || !file_non_empty(&paths.det_model) {
        on_progress("Downloading PP-OCRv5_mobile_det.onnx...");
        download_atomic(DET_URL, &paths.det_model)?;
    }

    if force || !file_non_empty(&paths.rec_model) {
        on_progress("Downloading PP-OCRv5_mobile_rec.onnx...");
        download_atomic(REC_URL, &paths.rec_model)?;
    }

    if force || !file_non_empty(&paths.dict_file) {
        on_progress("Preparing ppocrv5_dict.txt...");
        let yml_text = if let Some(local) = local_paddlex_yml() {
            match fs::read_to_string(&local) {
                Ok(text) => {
                    tracing::info!("extracting dictionary from local {}", local.display());
                    text
                }
                Err(err) => {
                    tracing::warn!("failed to read local {}: {err}", local.display());
                    fetch_text(REC_YML_URL)?
                }
            }
        } else {
            fetch_text(REC_YML_URL)?
        };
        let entries = extract_character_dict(&yml_text)?;
        if entries.is_empty() {
            bail!("extracted PP-OCRv5 character_dict is empty");
        }
        let content = entries.join("\n") + "\n";
        write_atomic(&paths.dict_file, content.as_bytes())?;
    }

    on_progress("PaddleOCR models ready.");
    Ok(paths)
}

fn local_paddlex_yml() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let path = home.join(".paddlex/official_models/PP-OCRv5_mobile_rec/inference.yml");
    path.is_file().then_some(path)
}

fn download_atomic(url: &str, dest: &Path) -> Result<()> {
    let mut response = ureq::get(url)
        .call()
        .with_context(|| format!("failed to GET {url}"))?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read response body from {url}"))?;
    if bytes.is_empty() {
        bail!("downloaded empty file from {url}");
    }
    write_atomic(dest, &bytes)
}

fn fetch_text(url: &str) -> Result<String> {
    let mut response = ureq::get(url)
        .call()
        .with_context(|| format!("failed to GET {url}"))?;
    response
        .body_mut()
        .read_to_string()
        .with_context(|| format!("failed to read text response from {url}"))
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = dest.with_extension("part");
    {
        let mut f = fs::File::create(&tmp)
            .with_context(|| format!("failed to create temp file {}", tmp.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("failed to write temp file {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("failed to sync temp file {}", tmp.display()))?;
    }
    fs::rename(&tmp, dest)
        .with_context(|| format!("failed to rename {} -> {}", tmp.display(), dest.display()))?;
    Ok(())
}

/// Extract `PostProcess.character_dict` YAML sequence entries in exact order.
pub fn extract_character_dict(yaml: &str) -> Result<Vec<String>> {
    let mut in_dict = false;
    let mut dict_indent: Option<usize> = None;
    let mut entries = Vec::new();

    for raw_line in yaml.lines() {
        if !in_dict {
            if raw_line.trim() == "character_dict:" {
                in_dict = true;
                dict_indent = Some(raw_line.bytes().take_while(|b| *b == b' ').count());
            }
            continue;
        }

        if raw_line.trim().is_empty() {
            continue;
        }

        let indent = raw_line.bytes().take_while(|b| *b == b' ').count();
        let trimmed = &raw_line[indent..];
        if let Some(rest) = trimmed.strip_prefix("- ") {
            entries.push(parse_yaml_scalar(rest));
        } else if trimmed == "-" {
            entries.push(String::new());
        } else {
            let _ = dict_indent;
            break;
        }
    }

    if !in_dict {
        bail!("character_dict section not found in inference.yml");
    }

    Ok(entries)
}

fn parse_yaml_scalar(raw: &str) -> String {
    let s = raw.trim_end_matches('\r');
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('x') => {
                        let hex: String = chars.by_ref().take(2).collect();
                        if let Ok(v) = u8::from_str_radix(&hex, 16) {
                            out.push(v as char);
                        }
                    }
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(v) = u32::from_str_radix(&hex, 16)
                            && let Some(c) = char::from_u32(v)
                        {
                            out.push(c);
                        }
                    }
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ppocrv5_yaml_scalars() {
        let sample = "\
PostProcess:
  name: CTCLabelDecode
  character_dict:
  - \u{3000}
  - 一
  - '!'
  - '\"'
  - ''''
  - \"\\\\\"
  - '0'
  - 🇩🇪
OtherSection:
  foo: bar
";
        let dict = extract_character_dict(sample).unwrap();
        assert_eq!(dict, vec!["\u{3000}", "一", "!", "\"", "'", "\\", "0", "🇩🇪"]);
    }

    #[test]
    fn errors_when_missing_character_dict() {
        assert!(extract_character_dict("Global:\n  model_name: test\n").is_err());
    }
}
