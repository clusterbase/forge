import { render, waitFor } from "@testing-library/react";
import { expect, test } from "vitest";
import { DiffView } from "./diff-view";

function rendered(container: HTMLElement) {
  return container.querySelector("diffs-container")?.shadowRoot?.querySelector("pre");
}

test("renders both sides of a change in the chosen layout", async () => {
  const props = { name: "a.ts", oldText: "const a = 1;\n", newText: "const a = 2;\n", theme: "auto" as const };
  const { container, rerender } = render(<DiffView {...props} layout="unified" />);
  await waitFor(() => expect(rendered(container)?.querySelector('[data-line-type="change-deletion"][data-line]')).toHaveTextContent("const a = 1;"));
  expect(rendered(container)?.querySelector('[data-line-type="change-addition"][data-line]')).toHaveTextContent("const a = 2;");
  expect(rendered(container)).toHaveAttribute("data-diff-type", "single");
  rerender(<DiffView {...props} layout="split" />);
  await waitFor(() => expect(rendered(container)).toHaveAttribute("data-diff-type", "split"));
});
