/// Decoded chunk pixel data, normalized to u8.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct ChunkData {
    pub(crate) width: usize,
    pub(crate) stride: usize,
    pub(crate) data: Vec<u8>,
}

impl ChunkData {
    /// Samples of `len` pixels of row `y` from `x`, or fewer if the data ends before. It is
    /// shorter than the chunk if a sample is less than a byte.
    #[inline(always)]
    pub(crate) fn row(&self, x: usize, y: usize, len: usize) -> &[u8] {
        let start = (y * self.width + x) * self.stride;
        let end = (start + len * self.stride).min(self.data.len());
        self.data.get(start..end).unwrap_or_default()
    }
}

/// Identifies a specific chunk within a specific source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ChunkKey {
    pub(crate) source_idx: usize,
    pub(crate) chunk_idx: u32,
}

/// Decoded chunks by source and index. The samplers look up chunks for every output pixel, so
/// this is a plain table for each source instead of a `HashMap`.
#[derive(Default)]
pub(crate) struct ChunkMap {
    sources: Vec<Vec<Option<ChunkData>>>,
}

impl ChunkMap {
    pub(crate) fn get(&self, key: &ChunkKey) -> Option<&ChunkData> {
        self.sources
            .get(key.source_idx)?
            .get(key.chunk_idx as usize)?
            .as_ref()
    }

    /// Drop the chunks for which `keep` returns false.
    pub(crate) fn retain(&mut self, keep: impl Fn(&ChunkKey) -> bool) {
        for (source_idx, chunks) in self.sources.iter_mut().enumerate() {
            for (chunk_idx, chunk) in (0..).zip(chunks.iter_mut()) {
                let key = ChunkKey {
                    source_idx,
                    chunk_idx,
                };
                chunk.take_if(|_| !keep(&key));
            }
            // Free the table of a source that is no longer needed.
            if chunks.iter().all(Option::is_none) {
                *chunks = Vec::new();
            }
        }
    }
}

impl Extend<(ChunkKey, ChunkData)> for ChunkMap {
    fn extend<T: IntoIterator<Item = (ChunkKey, ChunkData)>>(&mut self, chunks: T) {
        for (key, chunk) in chunks {
            *slot(
                slot(&mut self.sources, key.source_idx),
                key.chunk_idx as usize,
            ) = Some(chunk);
        }
    }
}

/// The element at `idx`, after making the `Vec` long enough for it.
fn slot<T: Default>(v: &mut Vec<T>, idx: usize) -> &mut T {
    if v.len() <= idx {
        v.resize_with(idx + 1, T::default);
    }
    &mut v[idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_map_keeps_chunks_apart() {
        let key = |source_idx, chunk_idx| ChunkKey {
            source_idx,
            chunk_idx,
        };
        let chunk = |value| ChunkData {
            width: 1,
            stride: 1,
            data: vec![value],
        };
        let value = |map: &ChunkMap, key| map.get(&key).map(|chunk| chunk.data[0]);

        let mut map = ChunkMap::default();
        map.extend([(key(2, 5), chunk(25)), (key(0, 1), chunk(1))]);
        map.extend([(key(2, 0), chunk(20))]);
        assert_eq!(value(&map, key(2, 5)), Some(25));
        assert_eq!(value(&map, key(2, 0)), Some(20));
        assert_eq!(value(&map, key(0, 1)), Some(1));
        for missing in [key(0, 0), key(0, 2), key(1, 0), key(2, 6), key(3, 0)] {
            assert_eq!(value(&map, missing), None, "{missing:?}");
        }

        map.retain(|k| *k == key(2, 5));
        assert_eq!(value(&map, key(2, 5)), Some(25));
        assert_eq!(value(&map, key(2, 0)), None);
        assert_eq!(value(&map, key(0, 1)), None);
        assert_eq!(map.sources[0].capacity(), 0);

        map.extend([(key(0, 1), chunk(2))]);
        assert_eq!(value(&map, key(0, 1)), Some(2));
    }
}
