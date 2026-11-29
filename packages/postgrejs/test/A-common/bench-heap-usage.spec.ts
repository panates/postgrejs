import v8 from 'node:v8';
import vm from 'node:vm';
import { expect } from 'expect';
import { usedBytes } from '../../benchmark/runner/heap-usage.js';

/**
 * The benchmark suite's Peak Heap column, which used to read
 * `heapUsed` alone and therefore reported nothing for exactly the
 * scenarios it exists to compare: a `Buffer` is not on the JS heap, and
 * neither is a large string built out of one.
 *
 * This pins the accounting rather than the sampling - what is counted is
 * what was wrong.
 */
describe('benchmark heap accounting', () => {
  const MB = 1024 * 1024;
  const SIZE = 24 * MB;
  // A tenth of the allocation: the most the old `heapUsed` reading may
  // see of an allocation it never counted.
  const NEAR = SIZE / 10;
  // Half the allocation: the least a reading that does count it may see.
  // A tenth was not enough. The allocation can still set off a GC that
  // frees memory other tests left behind, and that comes off the sample
  // too: CI measured 20.2 MB of growth for this 24 MB Buffer on Node 24
  // (run 46257077503) after collectGarbage() had already run. What is
  // being told apart is counted against not counted - about 24 MB against
  // about 0 - and half sits far from both.
  const COUNTED = SIZE / 2;

  // What this pins is V8's accounting. Bun (JavaScriptCore) reports a
  // 24 MB Buffer in neither `heapUsed` nor `external` - measured on Bun
  // 1.4.2, only `rss` moves - and counts a large string in `heapUsed`, so
  // none of the three relations hold there.
  before(function () {
    if (process.versions.bun) this.skip();
  });

  /** What `usedBytes()` and `heapUsed` each make of holding `alloc()`. */
  /* Collected first, because allocating 24 MB of external memory can
     itself start a GC, and that one frees whatever the tests before this
     left behind - a 20 MB COPY export's buffers, for one - and takes it
     off both samples. In a full run that pulled the Buffer's growth down
     to 21.8 MB. */
  function growth(alloc: () => { length: number }) {
    collectGarbage();
    const beforeUsed = usedBytes();
    const beforeHeap = process.memoryUsage().heapUsed;
    const value = alloc();
    const used = usedBytes() - beforeUsed;
    const heap = process.memoryUsage().heapUsed - beforeHeap;
    // Read it, so nothing can be collected before the samples are taken.
    expect(value.length).toBeGreaterThan(0);
    return { used, heap };
  }

  it('should count a Buffer, which the heap figure alone never saw', () => {
    const { used, heap } = growth(() => Buffer.alloc(SIZE, 1));
    expect(used).toBeGreaterThan(COUNTED);
    // The old reading, kept here as the reason this test exists.
    expect(heap).toBeLessThan(NEAR);
  });

  it('should count a large string, which is off-heap too', () => {
    // `Buffer.toString()` on a large buffer hands V8 an external string,
    // which is how `pg` holds a bytea column - as `\x`-prefixed hex,
    // twice the bytes on the wire.
    const { used, heap } = growth(() =>
      Buffer.alloc(SIZE, 65).toString('latin1'),
    );
    expect(used).toBeGreaterThan(COUNTED);
    expect(heap).toBeLessThan(NEAR);
  });

  it('should not double-count array buffers, which external already holds', () => {
    // No deltas here: a GC between two samples can free more elsewhere
    // than this allocates, and the relation being pinned does not need
    // them - `arrayBuffers` is a part of `external`, so adding it on top
    // would count the same bytes twice.
    const buf = Buffer.alloc(SIZE, 1);
    const usage = process.memoryUsage();
    expect(buf.length).toStrictEqual(SIZE);
    expect(usage.arrayBuffers).toBeGreaterThan(SIZE - NEAR);
    expect(usage.arrayBuffers).toBeLessThanOrEqual(usage.external);
    expect(usedBytes()).toBeGreaterThan(SIZE - NEAR);
  });
});

/* The test runner is not started with --expose-gc. Turning the flag on at
   run time makes gc() available to a context created after it. */
function collectGarbage(): void {
  v8.setFlagsFromString('--expose-gc');
  (vm.runInNewContext('gc') as () => void)();
}
