import { expect, test } from "vitest";
import { formatBytes, formatUnixSeconds, timeAgo } from "./repository";

test("ages are compact and never negative", () => {
  const now = 1_000_000_000_000;
  const at = (secondsAgo: number) => timeAgo(now / 1000 - secondsAgo, now);
  expect(at(-30)).toBe("just now");
  expect(at(59)).toBe("just now");
  expect(at(90)).toBe("1m ago");
  expect(at(3 * 3_600)).toBe("3h ago");
  expect(at(40 * 86_400)).toBe("1mo ago");
  expect(at(800 * 86_400)).toBe("2y ago");
});

test("byte sizes use binary units", () => {
  expect(formatBytes(480)).toBe("480 B");
  expect(formatBytes(2_048)).toBe("2.0 KB");
  expect(formatBytes(5 * 1024 * 1024)).toBe("5.0 MB");
});

test("an unrepresentable timestamp formats as unknown instead of throwing", () => {
  expect(formatUnixSeconds(99_999_999_999_999n)).toBe("Unknown date");
  expect(formatUnixSeconds(1_700_000_000)).not.toBe("Unknown date");
});
