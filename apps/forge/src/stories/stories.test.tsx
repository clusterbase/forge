import { composeStories } from "@storybook/react-vite";
import { cleanup } from "@testing-library/react";
import { afterEach, test } from "vitest";

/** Every story must mount without throwing, so the catalogue cannot rot behind the app. */
const modules = import.meta.glob<Parameters<typeof composeStories>[0]>("../**/*.stories.tsx", { eager: true });

afterEach(cleanup);

for (const [file, module] of Object.entries(modules)) {
  const stories = composeStories(module) as Record<string, { run: () => Promise<void> }>;
  for (const [name, story] of Object.entries(stories)) {
    test(`${file.replace("../", "")} › ${name} renders`, () => story.run());
  }
}
