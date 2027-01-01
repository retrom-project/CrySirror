// SPDX-License-Identifier: MPL-2.0
// Non-blocking range prefetch coordinator for single-threaded CrySirror Web Workers.
// Pairs an `AsyncGroupContentReader` (`mode: "ASYNC"` over Worker-to-Worker MessagePort)
// with a bounded LRU mirroring Content I/O's 14 MiB L2 BlockPool and an in-flight byte
// semaphore so concurrent cold-WAN CG bursts stream at full throughput without evicting
// each other out of L2 RAM or blocking `frame()` / `AudioWorklet` on `Atomics.wait`.

export const PREFETCH_BLOCK_BYTES = 256 * 1024;
export const DEFAULT_WARM_MAX_BLOCKS = 48; // 12 MiB (< 14 MiB L2 RAM budget)
export const DEFAULT_MAX_INFLIGHT_BYTES = 6 * 1024 * 1024; // 6 MiB concurrency cap
export const DEFAULT_MAX_SINGLE_PREFETCH_BYTES = 8 * 1024 * 1024;
export const DEFAULT_L1_WARM_MAX_BYTES = 512 * 1024;
export const DEFAULT_FAILED_MAX_BLOCKS = 128;

export class PrefetchGate {
  constructor(options = {}) {
    this.blockSize = options.blockSize ?? PREFETCH_BLOCK_BYTES;
    this.warmMaxBlocks = options.warmMaxBlocks ?? DEFAULT_WARM_MAX_BLOCKS;
    this.failedMaxBlocks = options.failedMaxBlocks ?? DEFAULT_FAILED_MAX_BLOCKS;
    this.maxInflightBytes = options.maxInflightBytes ?? DEFAULT_MAX_INFLIGHT_BYTES;
    this.maxSinglePrefetchBytes =
      options.maxSinglePrefetchBytes ?? DEFAULT_MAX_SINGLE_PREFETCH_BYTES;
    this.l1WarmMaxBytes = options.l1WarmMaxBytes ?? DEFAULT_L1_WARM_MAX_BYTES;

    this.asyncByFile = new Map();
    this.syncByFile = new Map();
    this.fileSizes = new Map();
    this.warmBlocks = new Map(); // blockKey -> true (insertion-ordered LRU)
    this.failedBlocks = new Map(); // blockKey -> true (fallthrough to sync retromReadAt)
    this.inflightBlocks = new Map(); // blockKey -> Promise<void>
    this.inflightBytes = 0;
    this.waiters = [];
    this.controller = new AbortController();
    this.closed = false;
  }

  registerFile(fileIndex, sizeBytes, syncEntry, asyncEntry) {
    if (Number.isFinite(sizeBytes) && sizeBytes >= 0) {
      this.fileSizes.set(fileIndex, sizeBytes);
    }
    if (syncEntry) {
      this.syncByFile.set(fileIndex, syncEntry);
    }
    if (asyncEntry) {
      this.asyncByFile.set(fileIndex, asyncEntry);
    }
  }

  hasAsyncReader(fileIndex) {
    return this.asyncByFile.has(fileIndex);
  }

  #blockKey(fileIndex, blockIndex) {
    return `${fileIndex}:${blockIndex}`;
  }

  #clampRange(fileIndex, offset, length) {
    if (!Number.isFinite(offset) || !Number.isFinite(length) || offset < 0 || length <= 0) {
      return null;
    }
    const start = Math.floor(offset);
    let end = start + Math.ceil(length);
    const size = this.fileSizes.get(fileIndex);
    if (size !== undefined) {
      if (start >= size) return null;
      end = Math.min(end, size);
    }
    const clampedLen = Math.min(end - start, this.maxSinglePrefetchBytes);
    if (clampedLen <= 0) return null;
    return {
      offset: start,
      length: clampedLen,
      firstBlock: Math.floor(start / this.blockSize),
      lastBlock: Math.floor((start + clampedLen - 1) / this.blockSize),
    };
  }

  #markBlockWarm(fileIndex, blockIndex) {
    const key = this.#blockKey(fileIndex, blockIndex);
    this.failedBlocks.delete(key);
    if (this.warmBlocks.has(key)) {
      this.warmBlocks.delete(key);
    }
    this.warmBlocks.set(key, true);
    while (this.warmBlocks.size > this.warmMaxBlocks) {
      const oldest = this.warmBlocks.keys().next().value;
      if (oldest === undefined) break;
      this.warmBlocks.delete(oldest);
    }
  }

  #markBlockFailed(fileIndex, blockIndex) {
    const key = this.#blockKey(fileIndex, blockIndex);
    this.warmBlocks.delete(key);
    if (this.failedBlocks.has(key)) {
      this.failedBlocks.delete(key);
    }
    this.failedBlocks.set(key, true);
    while (this.failedBlocks.size > this.failedMaxBlocks) {
      const oldest = this.failedBlocks.keys().next().value;
      if (oldest === undefined) break;
      this.failedBlocks.delete(oldest);
    }
  }

  markRead(fileIndex, offset, length) {
    if (this.closed || !this.asyncByFile.has(fileIndex)) return;
    const range = this.#clampRange(fileIndex, offset, length);
    if (!range) return;
    for (let block = range.firstBlock; block <= range.lastBlock; block += 1) {
      this.#markBlockWarm(fileIndex, block);
    }
  }

  isRangeCached(fileIndex, offset, length) {
    if (this.closed) return true;
    const asyncEntry = this.asyncByFile.get(fileIndex);
    if (!asyncEntry || asyncEntry.reader?.stats?.closed) return true;
    const range = this.#clampRange(fileIndex, offset, length);
    if (!range) return true;
    for (let block = range.firstBlock; block <= range.lastBlock; block += 1) {
      const key = this.#blockKey(fileIndex, block);
      if (!this.warmBlocks.has(key) && !this.failedBlocks.has(key)) {
        return false;
      }
    }
    // Refresh MRU order on warm cache hits (failed blocks remain marked failed).
    for (let block = range.firstBlock; block <= range.lastBlock; block += 1) {
      const key = this.#blockKey(fileIndex, block);
      if (this.warmBlocks.has(key)) {
        this.#markBlockWarm(fileIndex, block);
      }
    }
    return true;
  }

  #acquireBudget(bytes) {
    const need = Math.min(bytes, this.maxInflightBytes);
    if (this.closed) return Promise.resolve(0);
    if (this.inflightBytes === 0 || this.inflightBytes + need <= this.maxInflightBytes) {
      this.inflightBytes += need;
      return Promise.resolve(need);
    }
    return new Promise((resolve) => {
      this.waiters.push({ need, resolve });
    });
  }

  #releaseBudget(granted) {
    if (granted > 0) {
      this.inflightBytes = Math.max(0, this.inflightBytes - granted);
    }
    while (this.waiters.length > 0) {
      const head = this.waiters[0];
      if (this.closed) {
        this.waiters.shift();
        head.resolve(0);
        continue;
      }
      if (this.inflightBytes === 0 || this.inflightBytes + head.need <= this.maxInflightBytes) {
        this.waiters.shift();
        this.inflightBytes += head.need;
        head.resolve(head.need);
      } else {
        break;
      }
    }
  }

  async prefetchRange(fileIndex, offset, length) {
    if (this.closed) return;
    const asyncEntry = this.asyncByFile.get(fileIndex);
    if (!asyncEntry || asyncEntry.reader?.stats?.closed) return;
    const range = this.#clampRange(fileIndex, offset, length);
    if (!range) return;

    const existingPromises = [];
    const missingBlocks = [];
    for (let block = range.firstBlock; block <= range.lastBlock; block += 1) {
      const key = this.#blockKey(fileIndex, block);
      if (this.warmBlocks.has(key)) {
        this.#markBlockWarm(fileIndex, block);
        continue;
      }
      if (this.failedBlocks.has(key)) {
        continue;
      }
      const inflight = this.inflightBlocks.get(key);
      if (inflight) {
        existingPromises.push(inflight);
      } else {
        missingBlocks.push(block);
      }
    }

    if (missingBlocks.length === 0) {
      if (existingPromises.length > 0) {
        await Promise.all(existingPromises);
      }
      return;
    }

    // Group contiguous missing blocks into minimal prefetch spans.
    const spans = [];
    let spanStart = missingBlocks[0];
    let spanEnd = missingBlocks[0];
    for (let i = 1; i < missingBlocks.length; i += 1) {
      if (missingBlocks[i] === spanEnd + 1) {
        spanEnd = missingBlocks[i];
      } else {
        spans.push([spanStart, spanEnd]);
        spanStart = missingBlocks[i];
        spanEnd = missingBlocks[i];
      }
    }
    spans.push([spanStart, spanEnd]);

    const fileSize = this.fileSizes.get(fileIndex);
    const syncEntry = this.syncByFile.get(fileIndex);
    const warmL1 =
      Boolean(syncEntry && typeof syncEntry.reader?.warmBlock === "function") &&
      range.length <= this.l1WarmMaxBytes;

    const newPromises = [];
    for (const [startBlock, endBlock] of spans) {
      const spanOffset = startBlock * this.blockSize;
      const rawEnd = (endBlock + 1) * this.blockSize;
      const spanEndByte = fileSize !== undefined ? Math.min(rawEnd, fileSize) : rawEnd;
      const spanLen = spanEndByte - spanOffset;
      if (spanLen <= 0) continue;

      const keys = [];
      for (let b = startBlock; b <= endBlock; b += 1) {
        keys.push(this.#blockKey(fileIndex, b));
      }

      const spanPromise = (async () => {
        const granted = await this.#acquireBudget(spanLen);
        if (this.closed) {
          this.#releaseBudget(granted);
          return;
        }
        const warmed = new Set();
        try {
          await asyncEntry.reader.prefetch(asyncEntry.fileId, spanOffset, spanLen, {
            signal: this.controller.signal,
            onBlock: (blockIndex, bytes) => {
              if (this.closed) return;
              warmed.add(blockIndex);
              this.#markBlockWarm(fileIndex, blockIndex);
              if (warmL1 && bytes) {
                try {
                  syncEntry.reader.warmBlock(syncEntry.fileId, blockIndex, bytes);
                } catch {}
              }
            },
          });
          // Also mark the covered blocks warm in case the async reader omits onBlock
          // (e.g., synthetic mock readers in unit tests).
          if (!this.closed) {
            for (let b = startBlock; b <= endBlock; b += 1) {
              this.#markBlockWarm(fileIndex, b);
            }
          }
        } catch {
          // Non-fatal: mark un-warmed blocks as failed so polling callers (`media.rs`,
          // `text_host.rs`) see `isRangeCached === true` and fall straight through
          // to synchronous `retromReadAt` instead of spinning `Empty` forever.
          if (!this.closed) {
            for (let b = startBlock; b <= endBlock; b += 1) {
              if (!warmed.has(b)) {
                this.#markBlockFailed(fileIndex, b);
              }
            }
          }
        } finally {
          for (const key of keys) {
            if (this.inflightBlocks.get(key) === spanPromise) {
              this.inflightBlocks.delete(key);
            }
          }
          this.#releaseBudget(granted);
        }
      })();

      for (const key of keys) {
        this.inflightBlocks.set(key, spanPromise);
      }
      newPromises.push(spanPromise);
    }

    await Promise.all([...existingPromises, ...newPromises]);
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    try {
      this.controller.abort();
    } catch {}
    const pending = this.waiters.splice(0, this.waiters.length);
    for (const waiter of pending) {
      waiter.resolve(0);
    }
    this.asyncByFile.clear();
    this.syncByFile.clear();
    this.fileSizes.clear();
    this.warmBlocks.clear();
    this.failedBlocks.clear();
    this.inflightBlocks.clear();
    this.inflightBytes = 0;
  }
}
