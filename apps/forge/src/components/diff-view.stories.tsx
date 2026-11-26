import type { Meta, StoryObj } from "@storybook/react-vite";
import { Panel } from "@/components/surface";
import { EDITOR_THEMES } from "@/lib/highlight";
import { RETRY_AFTER, RETRY_BEFORE } from "@/stories/fixtures";
import { DiffView } from "./diff-view";

const meta = {
  title: "Components/Diff view",
  component: DiffView,
  parameters: { layout: "padded" },
  args: {
    name: "retry.ts",
    oldText: RETRY_BEFORE,
    newText: RETRY_AFTER,
    layout: "unified",
    theme: "auto",
  },
  argTypes: {
    layout: { control: "inline-radio", options: ["unified", "split"] },
    theme: { control: "select", options: EDITOR_THEMES.map((theme) => theme.id) },
  },
  decorators: [(Story) => <Panel><Story /></Panel>],
} satisfies Meta<typeof DiffView>;
export default meta;

type Story = StoryObj<typeof meta>;

export const Unified: Story = {};
export const Split: Story = { args: { layout: "split" } };
export const TokyoNight: Story = { args: { theme: "tokyo-night" } };
export const PlainText: Story = { name: "Unknown language", args: { name: "NOTES" } };
