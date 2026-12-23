use serde::{Deserialize, Serialize};

use crate::capture::Rect;
use crate::ocr::OcrLine;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScriptFamily {
    Cjk,
    Latin,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextBlock {
    pub id: usize,
    pub text: String,
    pub bbox: Rect,
    pub line_boxes: Vec<Rect>,
    pub avg_line_height: f64,
    pub script_family: ScriptFamily,
}

pub fn detect_script_family(text: &str) -> ScriptFamily {
    let mut cjk = 0usize;
    let mut latin = 0usize;
    for ch in text.chars() {
        if is_cjk_char(ch) {
            cjk += 1;
        } else if ch.is_ascii_alphabetic() || is_latin_extended(ch) {
            latin += 1;
        }
    }
    if cjk > 0 && cjk >= latin {
        ScriptFamily::Cjk
    } else if latin > 0 {
        ScriptFamily::Latin
    } else {
        ScriptFamily::Other
    }
}

pub fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{309F}' // Hiragana
            | '\u{30A0}'..='\u{30FF}' // Katakana
            | '\u{3400}'..='\u{4DBF}' // CJK Ext A
            | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
            | '\u{F900}'..='\u{FAFF}' // CJK Compatibility
            | '\u{FF66}'..='\u{FF9F}' // Halfwidth Katakana
    )
}

pub fn is_kana(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{FF66}'..='\u{FF9F}'
    )
}

fn is_latin_extended(ch: char) -> bool {
    matches!(ch, '\u{00C0}'..='\u{024F}')
}

fn scripts_compatible(a: ScriptFamily, b: ScriptFamily) -> bool {
    !matches!(
        (a, b),
        (ScriptFamily::Cjk, ScriptFamily::Latin) | (ScriptFamily::Latin, ScriptFamily::Cjk)
    )
}

fn merged_script(a: ScriptFamily, b: ScriptFamily) -> ScriptFamily {
    match (a, b) {
        (ScriptFamily::Other, x) | (x, ScriptFamily::Other) => x,
        (x, _) => x,
    }
}

pub fn is_standalone_handle(text: &str) -> bool {
    let t = text.trim();
    if t.len() < 2 || !t.starts_with('@') || t.chars().any(char::is_whitespace) {
        return false;
    }
    t[1..]
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Merge individual OCR lines into coherent reading blocks/paragraphs.
pub fn group_lines(lines: &[OcrLine]) -> Vec<TextBlock> {
    if lines.is_empty() {
        return Vec::new();
    }

    let mut items: Vec<OcrLine> = lines
        .iter()
        .filter(|l| {
            let t = l.text.trim();
            !t.is_empty() && !is_standalone_handle(t)
        })
        .cloned()
        .collect();
    if items.is_empty() {
        return Vec::new();
    }

    // Sort roughly top-to-bottom, left-to-right.
    items.sort_by(|a, b| {
        let min_h = a.bbox.h.min(b.bbox.h).max(1.0);
        if (a.bbox.center_y() - b.bbox.center_y()).abs() <= min_h * 0.45 {
            a.bbox.x.total_cmp(&b.bbox.x)
        } else {
            a.bbox.y.total_cmp(&b.bbox.y)
        }
    });

    // Pass 1: join same-baseline horizontal fragments that are close together.
    let mut rows: Vec<TextBlock> = Vec::new();
    for line in items {
        let sf = detect_script_family(&line.text);
        let mut merged = false;
        if let Some(prev) = rows.last_mut() {
            let avg_h = prev.avg_line_height.min(line.bbox.h).max(1.0);
            let max_h = prev.avg_line_height.max(line.bbox.h).max(1.0);
            let same_baseline = (prev.bbox.center_y() - line.bbox.center_y()).abs() <= avg_h * 0.45;
            let h_gap = line.bbox.x - prev.bbox.right();
            let height_ratio = line.bbox.h / prev.avg_line_height.max(1.0);
            if same_baseline
                && h_gap >= -avg_h * 0.5
                && h_gap <= max_h * 1.2
                && (0.65..=1.55).contains(&height_ratio)
                && scripts_compatible(prev.script_family, sf)
            {
                let join_sf = merged_script(prev.script_family, sf);
                prev.text = join_fragments(&prev.text, &line.text, join_sf);
                prev.bbox = prev.bbox.union(&line.bbox);
                let n = prev.line_boxes.len() as f64;
                prev.avg_line_height = (prev.avg_line_height * n + line.bbox.h) / (n + 1.0);
                prev.line_boxes.push(line.bbox);
                prev.script_family = join_sf;
                merged = true;
            }
        }
        if !merged {
            rows.push(TextBlock {
                id: 0,
                text: line.text.trim().to_string(),
                bbox: line.bbox,
                line_boxes: vec![line.bbox],
                avg_line_height: line.bbox.h,
                script_family: sf,
            });
        }
    }

    // Re-sort rows top-to-bottom, then merge vertically into paragraphs.
    rows.sort_by(|a, b| {
        a.bbox
            .y
            .total_cmp(&b.bbox.y)
            .then_with(|| a.bbox.x.total_cmp(&b.bbox.x))
    });

    let mut blocks: Vec<TextBlock> = Vec::new();
    for row in rows {
        let mut best_idx: Option<usize> = None;
        let mut best_gap = f64::MAX;

        for (idx, block) in blocks.iter().enumerate() {
            if !can_merge_vertical(block, &row) {
                continue;
            }
            let gap = (row.bbox.y - block.bbox.bottom()).abs();
            if gap < best_gap {
                best_gap = gap;
                best_idx = Some(idx);
            }
        }

        if let Some(idx) = best_idx {
            let block = &mut blocks[idx];
            let join_sf = merged_script(block.script_family, row.script_family);
            block.text = join_lines(&block.text, &row.text, join_sf);
            let old_n = block.line_boxes.len() as f64;
            let new_n = row.line_boxes.len() as f64;
            block.avg_line_height =
                (block.avg_line_height * old_n + row.avg_line_height * new_n) / (old_n + new_n);
            block.bbox = block.bbox.union(&row.bbox);
            block.line_boxes.extend(row.line_boxes);
            block.script_family = join_sf;
        } else {
            blocks.push(row);
        }
    }

    // Assign sequential IDs in reading order.
    blocks.sort_by(|a, b| {
        let min_h = a.avg_line_height.min(b.avg_line_height).max(1.0);
        if (a.bbox.y - b.bbox.y).abs() <= min_h * 0.5 {
            a.bbox.x.total_cmp(&b.bbox.x)
        } else {
            a.bbox.y.total_cmp(&b.bbox.y)
        }
    });
    for (i, block) in blocks.iter_mut().enumerate() {
        block.id = i;
    }
    blocks
}

fn can_merge_vertical(upper: &TextBlock, lower: &TextBlock) -> bool {
    if !scripts_compatible(upper.script_family, lower.script_family) {
        return false;
    }

    let h_a = upper.avg_line_height.max(1.0);
    let h_b = lower.avg_line_height.max(1.0);
    let ratio = h_b / h_a;
    if !(0.65..=1.55).contains(&ratio) {
        return false;
    }

    let avg_h = (h_a + h_b) * 0.5;
    let v_gap = lower.bbox.y - upper.bbox.bottom();
    if v_gap < -0.2 * avg_h || v_gap > 0.85 * avg_h {
        return false;
    }

    // Reject clear horizontal column separation.
    let overlap_l = upper.bbox.x.max(lower.bbox.x);
    let overlap_r = upper.bbox.right().min(lower.bbox.right());
    let overlap_w = (overlap_r - overlap_l).max(0.0);
    let min_w = upper.bbox.w.min(lower.bbox.w).max(1.0);
    let overlap_ratio = overlap_w / min_w;

    let left_aligned = (upper.bbox.x - lower.bbox.x).abs() <= 1.5 * avg_h;
    if overlap_w <= 0.0 {
        return false;
    }

    left_aligned || overlap_ratio >= 0.35
}

fn join_fragments(a: &str, b: &str, script: ScriptFamily) -> String {
    let a = a.trim_end();
    let b = b.trim_start();
    if script == ScriptFamily::Cjk {
        format!("{a}{b}")
    } else {
        format!("{a} {b}")
    }
}

fn join_lines(a: &str, b: &str, script: ScriptFamily) -> String {
    let a = a.trim_end();
    let b = b.trim_start();
    if script == ScriptFamily::Cjk {
        format!("{a}{b}")
    } else if let Some(stem) = a.strip_suffix('-')
        && stem
            .chars()
            .last()
            .map(|c| c.is_alphabetic())
            .unwrap_or(false)
        && b.chars()
            .next()
            .map(|c| c.is_lowercase())
            .unwrap_or(false)
    {
        format!("{stem}{b}")
    } else {
        format!("{a} {b}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x: f64, y: f64, w: f64, h: f64) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            bbox: Rect::new(x, y, w, h),
        }
    }

    #[test]
    fn merges_multiline_latin_paragraph() {
        let lines = vec![
            line("No hay mal que", 100.0, 100.0, 260.0, 24.0),
            line("por bien no venga", 100.0, 132.0, 280.0, 24.0),
        ];
        let blocks = group_lines(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "No hay mal que por bien no venga");
        assert_eq!(blocks[0].line_boxes.len(), 2);
    }

    #[test]
    fn keeps_side_by_side_columns_separate() {
        let lines = vec![
            line("Left column line one", 40.0, 100.0, 220.0, 20.0),
            line("Left column line two", 40.0, 126.0, 220.0, 20.0),
            line("Right column line one", 420.0, 100.0, 220.0, 20.0),
            line("Right column line two", 420.0, 126.0, 220.0, 20.0),
        ];
        let blocks = group_lines(&lines);
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].text.starts_with("Left"));
        assert!(blocks[1].text.starts_with("Right"));
    }

    #[test]
    fn does_not_merge_latin_header_with_cjk_caption() {
        let lines = vec![
            line("Comments", 100.0, 100.0, 140.0, 22.0),
            line("猫の手も借りたい", 100.0, 130.0, 200.0, 22.0),
        ];
        let blocks = group_lines(&lines);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].script_family, ScriptFamily::Latin);
        assert_eq!(blocks[1].script_family, ScriptFamily::Cjk);
    }

    #[test]
    fn joins_cjk_lines_without_spaces() {
        let lines = vec![
            line("今日はとても", 100.0, 100.0, 180.0, 24.0),
            line("いい天気ですね", 100.0, 132.0, 200.0, 24.0),
        ];
        let blocks = group_lines(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "今日はとてもいい天気ですね");
    }

    #[test]
    fn dehyphenates_latin_word_wrap() {
        let lines = vec![
            line("Das ist unglaub-", 100.0, 100.0, 200.0, 20.0),
            line("lich gut gemacht", 100.0, 126.0, 200.0, 20.0),
        ];
        let blocks = group_lines(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Das ist unglaublich gut gemacht");
    }

    #[test]
    fn excludes_standalone_handles_from_grouping() {
        let lines = vec![
            line("Jacku", 40.0, 900.0, 60.0, 18.0),
            line("@Doodcijenebejxi", 40.0, 922.0, 150.0, 16.0),
        ];
        let blocks = group_lines(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Jacku");
    }
}
