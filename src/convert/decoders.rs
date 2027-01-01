use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tiff::decoder::Decoder;

pub(super) type SourceDecoder = Decoder<BufReader<File>>;

/// How many unused decoders stay open. Each thread can use one more, so the total is well
/// below the default limit of open files, which can be as low as 256 (macOS).
const MAX_IDLE_DECODERS: usize = 64;

/// Decoders of the source files. They are opened when needed and reused, but only a limited
/// number of them stays open.
pub(super) struct DecoderPool {
    paths: Vec<PathBuf>,
    /// Pairs of a source index and its decoder, the least recently used one first.
    idle: Mutex<VecDeque<(usize, SourceDecoder)>>,
    max_idle: usize,
}

impl DecoderPool {
    pub(super) fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            idle: Mutex::default(),
            max_idle: MAX_IDLE_DECODERS,
        }
    }

    /// Call `f` with a decoder of a source. Nobody else uses the decoder in the meantime.
    ///
    /// Errors are prefixed with the path of the source, so `f` doesn't need to do it.
    pub(super) fn with_decoder<T>(
        &self,
        source_idx: usize,
        f: impl FnOnce(&mut SourceDecoder) -> Result<T, Box<dyn std::error::Error>>,
    ) -> Result<T, Box<dyn std::error::Error>> {
        let path = &self.paths[source_idx];
        let decoder = match self.take_idle(source_idx) {
            Some(decoder) => Ok(decoder),
            None => open(path),
        };
        let (result, decoder) = decoder
            .and_then(|mut decoder| Ok((f(&mut decoder)?, decoder)))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // After an error, the decoder is closed instead because its state is unknown.
        self.put_idle(source_idx, decoder);
        Ok(result)
    }

    fn take_idle(&self, source_idx: usize) -> Option<SourceDecoder> {
        let mut idle = self.idle.lock().unwrap();
        let position = idle.iter().rposition(|(idx, _)| *idx == source_idx)?;
        idle.remove(position).map(|(_, decoder)| decoder)
    }

    fn put_idle(&self, source_idx: usize, decoder: SourceDecoder) {
        let mut idle = self.idle.lock().unwrap();
        idle.push_back((source_idx, decoder));
        if idle.len() > self.max_idle {
            idle.pop_front();
        }
    }
}

fn open(path: &Path) -> Result<SourceDecoder, Box<dyn std::error::Error>> {
    Ok(Decoder::new(BufReader::new(File::open(path)?))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(files: usize, max_idle: usize) -> DecoderPool {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ycbcr-jpeg.tif");
        DecoderPool {
            max_idle,
            ..DecoderPool::new(vec![path; files])
        }
    }

    fn idle_sources(pool: &DecoderPool) -> Vec<usize> {
        let idle = pool.idle.lock().unwrap();
        idle.iter().map(|(source_idx, _)| *source_idx).collect()
    }

    #[test]
    fn closes_the_least_recently_used_decoder() {
        let pool = pool(4, 2);
        for (source_idx, expected) in [
            (0, &[0][..]),
            (1, &[0, 1]),
            (0, &[1, 0]), // reused
            (2, &[0, 2]),
            (3, &[2, 3]),
            (0, &[3, 0]), // opened again
        ] {
            let size = pool.with_decoder(source_idx, |d| Ok(d.dimensions()?));
            assert_eq!(size.unwrap(), (24, 32));
            assert_eq!(idle_sources(&pool), expected);
        }
    }

    #[test]
    fn opens_another_decoder_if_one_is_in_use() {
        let pool = pool(1, 2);
        pool.with_decoder(0, |_| pool.with_decoder(0, |_| Ok(())))
            .unwrap();
        assert_eq!(idle_sources(&pool), [0, 0]);
    }

    #[test]
    fn closes_the_decoder_after_an_error() {
        let pool = pool(1, 2);
        let result: Result<(), _> = pool.with_decoder(0, |_| Err("broken".into()));
        let expected = format!("{}: broken", pool.paths[0].display());
        assert_eq!(result.unwrap_err().to_string(), expected);
        assert!(idle_sources(&pool).is_empty());
    }
}
