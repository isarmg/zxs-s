import { test } from "node:test";

export function browserTest() {
  const shard = process.env.ZXS_BROWSER_SHARD;
  if (shard === undefined) return test;

  const [, position, size] = /^([1-9]\d*)\/([1-9]\d*)$/.exec(shard) ?? [];
  const index = Number(position);
  const count = Number(size);
  if (!Number.isSafeInteger(index) || !Number.isSafeInteger(count) || index > count) {
    throw new Error("ZXS_BROWSER_SHARD must be index/count, with indices starting at 1");
  }

  let registered = 0;
  return (...args) => {
    // Select a top-level test together with the subtests it runs in its own fixture.
    if (registered++ % count === index - 1) return test(...args);
    return Promise.resolve();
  };
}
