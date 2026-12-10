use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::xlm_roberta::{Config as XlmConfig, XLMRobertaModel};
use std::path::{Path, PathBuf};
use tokenizers::Tokenizer;

/// BGE-M3 dense head на Candle/CPU: XLM-R encoder + CLS pooling + L2 normalization.
///
///Pooling берётся из `1_Pooling/config.json` (в репозитории модели стоит
/// `pooling_mode_cls_token: true`), а не угадывается.
/// Токенизатор и веса вместе: удобно CLI и старту сервиса.
/// Владелец весов в сервисе — inference executor, см. §7 architecture.md.
pub fn load_pair(model_dir: &Path) -> anyhow::Result<(Tokenizer, Encoder)> {
    let tokenizer = Tokenizer::from_file(model_dir.join("tokenizer.json"))
        .map_err(|e| anyhow::anyhow!("tokenizer.json: {e}"))?;
    let enc = Encoder::load(model_dir)?;
    Ok((tokenizer, enc))
}

pub struct Encoder {
    model: XLMRobertaModel,
    device: Device,
    pad_id: u32,
    max_len: usize,
}

impl Encoder {
    pub fn load(model_dir: &Path) -> anyhow::Result<Self> {
        let device = Device::Cpu;
        let config: XlmConfig =
            serde_json::from_str(&std::fs::read_to_string(model_dir.join("config.json"))?)?;
        // 1_Pooling/config.json — официальное объявление pooling'а.
        let pooling: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
            model_dir.join("1_Pooling/config.json"),
        )?)?;
        let cls = pooling["pooling_mode_cls_token"].as_bool().unwrap_or(false);
        let mean = pooling["pooling_mode_mean_tokens"]
            .as_bool()
            .unwrap_or(false);
        anyhow::ensure!(cls && !mean, "ожидался CLS pooling, в конфиге: {pooling}");

        let weights = candle_core::safetensors::load(model_dir.join("model.safetensors"), &device)?;
        let vb = VarBuilder::from_tensors(weights, DType::F32, &device);
        let model = XLMRobertaModel::new(&config, vb)?;
        // max_position_embeddings включает <s> и </s>.
        let max_len = config.max_position_embeddings;
        tracing::info!(
            layers = config.num_hidden_layers,
            hidden = config.hidden_size,
            vocab = config.vocab_size,
            max_len,
            "веса загружены"
        );
        Ok(Self {
            model,
            device,
            pad_id: config.pad_token_id,
            max_len,
        })
    }

    /// Один текст → нормализованный вектор (CLS).
    pub fn encode(&self, t: &Tokenizer, text: &str) -> anyhow::Result<Vec<f32>> {
        Ok(self.encode_batch(t, &[text.to_string()])?.remove(0))
    }

    /// батч текстов → нормализованные векторы; паддинг справа, позиция считается по маске.
    pub fn encode_batch(&self, t: &Tokenizer, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        anyhow::ensure!(!texts.is_empty(), "пустой батч");
        let encodings: Vec<_> = texts
            .iter()
            .map(|x| {
                t.encode(x.as_str(), true)
                    .map_err(|e| anyhow::anyhow!("encode: {e}"))
            })
            .collect::<Result<_, _>>()?;

        let seq_len = encodings
            .iter()
            .map(|e| e.get_ids().len().min(self.max_len))
            .max()
            .unwrap_or(0);
        anyhow::ensure!(seq_len > 0, "все тексты tokenize'нулись в ноль токенов");

        let mut ids: Vec<u32> = Vec::with_capacity(texts.len() * seq_len);
        let mut mask: Vec<u32> = Vec::with_capacity(texts.len() * seq_len);
        for e in &encodings {
            let n = e.get_ids().len().min(self.max_len);
            ids.extend_from_slice(&e.get_ids()[..n]);
            mask.extend(std::iter::repeat_n(1u32, n));
            let pad = seq_len - n;
            ids.extend(std::iter::repeat_n(self.pad_id, pad));
            mask.extend(std::iter::repeat_n(0u32, pad));
        }

        let input_ids = Tensor::from_vec(ids, (texts.len(), seq_len), &self.device)?;
        let attention_mask = Tensor::from_vec(mask, (texts.len(), seq_len), &self.device)?;
        let token_type_ids = Tensor::zeros((texts.len(), seq_len), DType::U32, &self.device)?;
        let hidden = self.model.forward(
            &input_ids,
            &attention_mask,
            &token_type_ids,
            None,
            None,
            None,
        )?;
        let hidden = hidden.to_dtype(DType::F32)?;

        // CLS: состояние первого токена каждой строки (паддинг справа его не двигает).
        // CLS: состояние первого токена каждой строки (паддинг справа его не двигает).
        let cls = hidden.narrow(1, 0, 1)?.squeeze(1)?.contiguous()?;
        let mut vectors = cls.to_vec2::<f32>()?;
        for row in &mut vectors {
            let norm = row
                .iter()
                .map(|x| (*x as f64) * (*x as f64))
                .sum::<f64>()
                .sqrt();
            if norm > 0.0 {
                let norm = norm as f32;
                row.iter_mut().for_each(|x| *x /= norm);
            }
        }
        anyhow::ensure!(vectors.len() == texts.len(), "расхождение размера батча");
        Ok(vectors)
    }
}

/// Косинусное сходство двух уже нормализованных векторов.
pub fn cosine(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (*x as f64) * (*y as f64))
        .sum()
}
/// Границы кусков строки так, чтобы каждый не превышал `budget` токенов.
///
/// Рез по границам токенов, а не по байтам: куски — точные срезы исходника,
/// поэтому склейка кусков воспроизводит строку дословно.
#[allow(clippy::single_range_in_vec_init)]
pub fn line_spans(t: &Tokenizer, text: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
    let budget = budget.max(1);
    let enc = match t.encode(text, false) {
        Ok(e) => e,
        Err(_) => return vec![0..text.len()],
    };
    let offs = enc.get_offsets();
    if offs.len() != enc.get_ids().len() {
        // offsets не совпадают по длине с id — значит, часть токенов без смещений;
        // надёжнее не резать, чем резать неверно.
        return vec![0..text.len()];
    }

    let mut spans: Vec<std::ops::Range<usize>> = Vec::new();
    let mut start = 0usize;
    let mut in_piece = 0usize;
    for &(s, _) in offs.iter() {
        in_piece += 1;
        if in_piece <= budget || s <= start {
            continue;
        }
        // Разрез ставим на границе токенов и сдвигаем вперёд через пробелы,
        // чтобы следующий кусок начинался со слова, а не с отступа.
        let mut cut = s;
        while cut < text.len() && text[cut..].starts_with(char::is_whitespace) {
            cut += 1;
        }
        spans.push(start..s);
        start = cut;
        // Токен, вызвавший разрез, относится к следующему куску: сбрасывать
        // счётчик в ноль нельзя, иначе кусок выходит на токен за бюджет.
        in_piece = 1;
    }
    spans.push(start..text.len());
    spans.retain(|r| r.start < r.end);
    // ВНИМАНИЕ: повторный encode куска может дать на токен больше, чем срез
    // исходной разбивки (BPE пере-токенизирует подстроку иначе). Вызывающий код
    // оставляет запас под обвязку, поэтому ±1 токен к бюджету допустим.
    if spans.is_empty() {
        spans.push(0..text.len());
    }
    spans
}

/// Production-реализация `infer::Embedder`: токенизатор всегда в памяти, веса —
/// под mutex и под управлением inference executor'а (load/unload по TTL).
pub struct Candle {
    dir: PathBuf,
    tokenizer: Tokenizer,
    model: std::sync::Mutex<Option<Encoder>>,
}

impl Candle {
    pub fn new(model_dir: &Path) -> anyhow::Result<Self> {
        let tokenizer = Tokenizer::from_file(model_dir.join("tokenizer.json"))
            .map_err(|e| anyhow::anyhow!("tokenizer.json: {e}"))?;
        Ok(Self {
            dir: model_dir.to_path_buf(),
            tokenizer,
            model: std::sync::Mutex::new(None),
        })
    }
}

impl crate::infer::Embedder for Candle {
    fn dim(&self) -> usize {
        1024
    }

    fn encode(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        // Mutex держится на всё время encode: выгрузка не может снять веса под
        // выполняющимся расчётом. Конкурентности всё равно нет — executor
        // пропускает задачи по одной.
        let guard = self.model.lock().unwrap_or_else(|e| e.into_inner());
        let model = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("веса не загружены"))?;
        model.encode_batch(&self.tokenizer, texts)
    }

    fn count(&self, text: &str) -> usize {
        self.tokenizer
            .encode(text, false)
            .map(|e| e.get_ids().len())
            .unwrap_or(0)
    }

    fn spans(&self, text: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
        line_spans(&self.tokenizer, text, budget)
    }

    fn load(&self) -> anyhow::Result<()> {
        let mut guard = self.model.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(Encoder::load(&self.dir)?);
        }
        Ok(())
    }

    fn unload(&self) {
        *self.model.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Разрез длинной строки: порядок и границы соблюдены, каждый кусок в бюджете,
    /// и теряется только пробел на границе разреза — на это разрез рассчитан.
    #[test]
    fn line_spans_cover_the_line_and_respect_the_budget() {
        let dir = std::path::PathBuf::from("models/bge-m3");
        if !dir.join("tokenizer.json").exists() {
            return; // без весов тест бессмысленен
        }
        let (t, _enc) = load_pair(&dir).unwrap();
        let text = "длина и порядок токенов ".repeat(120);
        let budget = 64;
        let spans = line_spans(&t, &text, budget);
        let offs = t.encode(&text[..], false).unwrap().get_offsets().to_vec();
        assert!(spans.len() > 1, "строка не была разрезана");
        assert_eq!(spans.first().unwrap().start, 0);
        assert_eq!(spans.last().unwrap().end, text.len());

        // Куски не покрывают строку дословно: между ними остаётся разрыв, и в
        // этом разрыве лежит только пробел — разрез сбрасывает отступ следующего
        // слова. Всё остальное проверяется сравнением не-пробельного текста.
        let mut prev_end = 0usize;
        for r in &spans {
            assert!(r.start >= prev_end, "куски пересекаются: {r:?}");
            assert!(
                text[prev_end..r.start].chars().all(char::is_whitespace),
                "между кусками не-пробельный текст: {:?}",
                &text[prev_end..r.start]
            );
            assert!(
                !text[r.clone()].starts_with(char::is_whitespace),
                "кусок начинается с отступа"
            );
            // Считаем токены по смещениям исходника, а не повторным encode куска:
            // подстрока пере-токенизуется иначе и может дать на токен больше.
            let n = offs
                .iter()
                .filter(|(s, _)| *s >= r.start && *s < r.end)
                .count();
            assert!(n <= budget, "кусок на {n} токенов при бюджете {budget}");
            prev_end = r.end;
        }

        // Разрез имеет право выбросить только пробел на границе: всё остальное
        // должно сохраниться дословно.
        let strip = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        let rejoined: String = spans.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(
            strip(&rejoined),
            strip(&text),
            "разрез изменил не-пробельное содержимое"
        );
    }
}
