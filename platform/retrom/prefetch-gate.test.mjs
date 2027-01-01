// SPDX-License-Identifier: MPL-2.0
import test from "node:test";
import assert from "node:assert/strict";
import { PrefetchGate } from "./prefetch-gate.mjs";

test("PrefetchGate returns cached=true and resolves immediately when no async reader is attached", async () => {
  const gate = new PrefetchGate();
  assert.equal(gate.isRangeCached(0, 0, 4096), true);
  await gate.prefetchRange(0, 0, 1024 * 1024);
  gate.close();
});

test("PrefetchGate deduplicates overlapping block fetches, warms L1 only for small reads, and enforces LRU + budget", async () => {
  const blockSize = 1024;
  const gate = new PrefetchGate({
    blockSize,
    warmMaxBlocks: 4,
    maxInflightBytes: 2048,
    maxSinglePrefetchBytes: 4096,
    l1WarmMaxBytes: 1024,
  });

  const warmedL1 = [];
  const syncReader = {
    warmBlock(fileId, blockIndex, bytes) {
      warmedL1.push([fileId, blockIndex, bytes.length]);
      return true;
    },
  };

  let active = 0;
  let maxActiveBytes = 0;
  let activeBytes = 0;
  const fetchCalls = [];
  const asyncReader = {
    async prefetch(fileId, offset, length, opts) {
      fetchCalls.push([fileId, offset, length]);
      active += 1;
      activeBytes += length;
      maxActiveBytes = Math.max(maxActiveBytes, activeBytes);
      await new Promise((r) => setTimeout(r, 15));
      const first = Math.floor(offset / blockSize);
      const last = Math.floor((offset + length - 1) / blockSize);
      for (let b = first; b <= last; b += 1) {
        opts?.onBlock?.(b, new Uint8Array(blockSize).fill(b), "network");
      }
      activeBytes -= length;
      active -= 1;
      return length;
    },
  };

  gate.registerFile(0, 8192, { reader: syncReader, fileId: "f0" }, { reader: asyncReader, fileId: "f0" });

  // Cold miss initially.
  assert.equal(gate.isRangeCached(0, 0, 512), false);

  // Two concurrent small header prefetches hitting block 0 deduplicate into ONE fetch and warm L1.
  await Promise.all([gate.prefetchRange(0, 0, 512), gate.prefetchRange(0, 100, 400)]);
  assert.equal(fetchCalls.length, 1);
  assert.deepEqual(fetchCalls[0], ["f0", 0, 1024]);
  assert.equal(gate.isRangeCached(0, 0, 512), true);
  assert.deepEqual(warmedL1, [["f0", 0, 1024]]);

  // Large read (> l1WarmMaxBytes = 1024) populates L2 warmBlocks without thrashing L1,
  // and obeys maxInflightBytes = 2048 across concurrent bursts.
  warmedL1.length = 0;
  fetchCalls.length = 0;
  await Promise.all([
    gate.prefetchRange(0, 1024, 2048), // blocks 1..2 (2048 B)
    gate.prefetchRange(0, 3072, 2048), // blocks 3..4 (2048 B) -> queued behind budget!
  ]);
  assert.equal(maxActiveBytes, 2048, "in-flight bytes must respect semaphore budget");
  assert.equal(warmedL1.length, 0, "large CG fetches must not evict hot L1 headers");
  assert.equal(fetchCalls.length, 2);

  // LRU capacity is 4 blocks: blocks 1, 2, 3, 4 are warm, block 0 was evicted.
  assert.equal(gate.isRangeCached(0, 0, 512), false);
  assert.equal(gate.isRangeCached(0, 1024, 4096), true);

  // markRead refreshes warmBlocks after a direct sync read.
  gate.markRead(0, 0, 512);
  assert.equal(gate.isRangeCached(0, 0, 512), true);

  gate.close();
});

test("PrefetchGate handles oversized single request without deadlocking, swallows errors, and aborts cleanly on close", async () => {
  const gate = new PrefetchGate({
    blockSize: 1024,
    warmMaxBlocks: 8,
    maxInflightBytes: 2048,
    maxSinglePrefetchBytes: 4096,
  });

  let sawAbort = false;
  let callIndex = 0;
  const asyncReader = {
    async prefetch(_fileId, _offset, length, opts) {
      callIndex += 1;
      if (callIndex === 1) {
        // Oversized 3072 > maxInflightBytes(2048) still runs when queue is idle.
        return length;
      }
      if (callIndex === 2) {
        throw new Error("simulated WAN error");
      }
      return new Promise((_resolve, reject) => {
        opts?.signal?.addEventListener("abort", () => {
          sawAbort = true;
          reject(new Error("aborted"));
        });
      });
    },
  };

  gate.registerFile(1, 16384, null, { reader: asyncReader, fileId: "f1" });

  // Oversized single request completes cleanly without deadlock.
  await gate.prefetchRange(1, 0, 3072);
  assert.equal(gate.isRangeCached(1, 0, 3072), true);

  // Prefetch error resolves cleanly (non-fatal) AND marks blocks failed so polling
  // callers (`media.rs` / `text_host.rs`) fall through to sync `retromReadAt` instead
  // of spinning `Empty`, without spamming duplicate failing prefetches.
  await gate.prefetchRange(1, 4096, 1024);
  assert.equal(gate.isRangeCached(1, 4096, 1024), true);
  assert.equal(callIndex, 2);
  await gate.prefetchRange(1, 4096, 1024);
  assert.equal(callIndex, 2, "failed block should not re-trigger prefetch loop");
  // If sync read recovers later, markRead clears failed status and warms the block.
  gate.markRead(1, 4096, 1024);
  assert.equal(gate.isRangeCached(1, 4096, 1024), true);

  // Closed async reader immediately falls through (`isRangeCached -> true`, no RPCs).
  const closedReader = {
    stats: { closed: true },
    async prefetch() {
      throw new Error("must not call prefetch on closed reader");
    },
  };
  gate.registerFile(2, 4096, null, { reader: closedReader, fileId: "f2" });
  assert.equal(gate.isRangeCached(2, 0, 1024), true);
  await gate.prefetchRange(2, 0, 1024);

  // In-flight + queued requests unwind cleanly on close().
  const p1 = gate.prefetchRange(1, 8192, 2048);
  const p2 = gate.prefetchRange(1, 10240, 2048);
  await Promise.resolve();
  gate.close();
  await Promise.all([p1, p2]);
  assert.equal(sawAbort, true);
  assert.equal(gate.isRangeCached(1, 8192, 2048), true);
});
