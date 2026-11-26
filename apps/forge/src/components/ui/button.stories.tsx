import type { Meta, StoryObj } from "@storybook/react-vite";
import { GitMerge } from "lucide-react";
import { Button } from "./button";

const VARIANTS = ["default", "outline", "secondary", "ghost", "destructive", "success", "link"] as const;

const meta = {
  title: "Components/Button",
  component: Button,
  tags: ["autodocs"],
  args: { children: "Create repository", variant: "default", size: "default" },
  argTypes: {
    variant: { control: "select", options: VARIANTS },
    size: { control: "select", options: ["xs", "sm", "default", "lg"] },
  },
} satisfies Meta<typeof Button>;
export default meta;

type Story = StoryObj<typeof meta>;

export const Default: Story = {};
export const Outline: Story = { args: { variant: "outline", children: "Try again" } };
export const Success: Story = { args: { variant: "success", children: <><GitMerge data-icon="inline-start" />Merge pull request</> } };
export const Destructive: Story = { args: { variant: "destructive", children: "Delete branch" } };
export const Disabled: Story = { args: { disabled: true } };
export const Variants: Story = {
  render: () => (
    <div className="flex flex-wrap items-center gap-3">
      {VARIANTS.map((variant) => (
        <Button key={variant} variant={variant}>{variant}</Button>
      ))}
    </div>
  ),
};
