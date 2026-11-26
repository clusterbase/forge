import type { Meta, StoryObj } from "@storybook/react-vite";
import { Panel } from "@/components/surface";
import { EDITOR_THEMES } from "@/lib/highlight";
import { RETRY_AFTER } from "@/stories/fixtures";
import { CodeView } from "./code-view";

const meta = {
  title: "Components/Code view",
  component: CodeView,
  parameters: { layout: "padded" },
  args: { name: "retry.ts", text: RETRY_AFTER, theme: "auto" },
  argTypes: { theme: { control: "select", options: EDITOR_THEMES.map((theme) => theme.id) } },
  decorators: [(Story) => <Panel><Story /></Panel>],
} satisfies Meta<typeof CodeView>;
export default meta;

type Story = StoryObj<typeof meta>;

export const Auto: Story = {};
export const Dracula: Story = { args: { theme: "dracula" } };
export const SolarizedLight: Story = { args: { theme: "solarized-light" } };
