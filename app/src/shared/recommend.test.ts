import { expect, test } from "bun:test";
import { recommend } from "./recommend";

test("even cadence first", () => {
  expect(recommend(60, 180)).toBe(3); // 180 fps: one refresh per frame
  expect(recommend(30, 180)).toBe(3); // 90 fps: two refreshes each (4x = 120 would be uneven)
  expect(recommend(60, 120)).toBe(2);
  expect(recommend(30, 120)).toBe(4);
  expect(recommend(59.94, 120)).toBe(2);
  expect(recommend(30, 60)).toBe(2);
});

test("no even option: the largest that fits", () => {
  expect(recommend(24, 180)).toBe(4); // 96 fps
  expect(recommend(24, 120)).toBe(4); // 96 fps
  expect(recommend(50, 120)).toBe(2); // 100 fps
});

test("never below 2x", () => {
  expect(recommend(60, 60)).toBe(2);
  expect(recommend(100, 120)).toBe(2);
});
