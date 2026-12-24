use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use image::{DynamicImage, RgbImage, imageops::FilterType};
use oar_ocr::core::config::{OrtExecutionProvider, OrtSessionConfig};
use oar_ocr::prelude::*;
use oar_ocr::processors::LimitType;
use serde::{Deserialize, Serialize};

use crate::capture::Rect;
use crate::models::ModelPaths;

const MIN_CONFIDENCE: f32 = 0.65;
const MIN_SINGLE_CHAR_CONFIDENCE: f32 = 0.90;
const MAX_OCR_SIDE: u32 = 1920;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrLine {
    pub text: String,
    pub confidence: f32,
    pub bbox: Rect,
}

pub struct OcrEngine {
    pipeline: OAROCR,
}

impl OcrEngine {
    pub fn load(models: &ModelPaths) -> Result<Self> {
        let t0 = Instant::now();
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let intra_threads = cpus.clamp(1, 6);

        let ort_cfg = OrtSessionConfig::new()
            .with_intra_threads(intra_threads)
            .with_inter_threads(1)
            .with_execution_providers(vec![OrtExecutionProvider::CPU]);

        // Match oar-ocr's PP-OCRv6 detection defaults (PaddleX OCR.yaml).
        let det_cfg = TextDetectionConfig {
            score_threshold: 0.3,
            box_threshold: 0.6,
            unclip_ratio: 1.5,
            max_candidates: 3000,
            limit_side_len: Some(64),
            limit_type: Some(LimitType::Min),
            max_side_len: Some(4000),
        };

        let rec_cfg = TextRecognitionConfig::default().with_score_threshold(MIN_CONFIDENCE);

        let pipeline = OAROCRBuilder::new(
            &models.det_model,
            &models.rec_model,
            &models.dict_file,
        )
        .ort_session(ort_cfg)
        .text_detection_config(det_cfg)
        .text_recognition_config(rec_cfg)
        .build()
        .map_err(|e| anyhow!("failed to initialize PaddleOCR pipeline: {e}"))?;

        tracing::info!(
            elapsed_ms = t0.elapsed().as_millis() as u64,
            intra_threads,
            "loaded PaddleOCR PP-OCRv6_small models"
        );
        Ok(Self { pipeline })
    }

    pub fn recognize_png(&self, png_bytes: &[u8]) -> Result<(u32, u32, Vec<OcrLine>)> {
        let img = image::load_from_memory(png_bytes).context("failed to decode PNG for OCR")?;
        let orig_w = img.width();
        let orig_h = img.height();
        let lines = self.recognize_image(&img)?;
        Ok((orig_w, orig_h, lines))
    }

    pub fn recognize_image(&self, img: &DynamicImage) -> Result<Vec<OcrLine>> {
        let t0 = Instant::now();
        let orig_w = img.width();
        let orig_h = img.height();
        let max_side = orig_w.max(orig_h);

        let (ocr_rgb, scale_back_x, scale_back_y): (RgbImage, f64, f64) =
            if max_side > MAX_OCR_SIDE {
                let ratio = MAX_OCR_SIDE as f64 / max_side as f64;
                let new_w = ((orig_w as f64 * ratio).round() as u32).max(1);
                let new_h = ((orig_h as f64 * ratio).round() as u32).max(1);
                let resized = img.resize_exact(new_w, new_h, FilterType::Triangle).to_rgb8();
                (
                    resized,
                    orig_w as f64 / new_w as f64,
                    orig_h as f64 / new_h as f64,
                )
            } else {
                (img.to_rgb8(), 1.0, 1.0)
            };

        let results = self
            .pipeline
            .predict(&[ocr_rgb])
            .map_err(|e| anyhow!("PaddleOCR prediction failed: {e}"))?;

        let mut lines = Vec::new();
        if let Some(page) = results.into_iter().next() {
            for region in page.text_regions {
                let Some(text) = region.text else {
                    continue;
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let conf = region.confidence.unwrap_or(0.0);
                let min_conf = if trimmed.chars().count() == 1 {
                    MIN_SINGLE_CHAR_CONFIDENCE
                } else {
                    MIN_CONFIDENCE
                };
                if conf < min_conf {
                    continue;
                }
                let bb = &region.bounding_box;
                let rect = Rect::from_ltrb(
                    bb.x_min() as f64 * scale_back_x,
                    bb.y_min() as f64 * scale_back_y,
                    bb.x_max() as f64 * scale_back_x,
                    bb.y_max() as f64 * scale_back_y,
                );
                if rect.w < 2.0 || rect.h < 2.0 {
                    continue;
                }
                lines.push(OcrLine {
                    text: trimmed.to_string(),
                    confidence: conf,
                    bbox: rect,
                });
            }
        }

        tracing::info!(
            elapsed_ms = t0.elapsed().as_millis() as u64,
            orig_w,
            orig_h,
            line_count = lines.len(),
            "PaddleOCR completed"
        );
        Ok(lines)
    }
}
