import type { Meta, StoryObj } from "@storybook/react-vite";
import { Avatar, CopyField, InlineCode, Notice, Panel, pillClass, SearchInput, TimeAgo } from "./surface";

const meta = { title: "Components/Surface", parameters: { layout: "padded" } } satisfies Meta;
export default meta;

type Story = StoryObj<typeof meta>;

export const Panels: Story = {
  render: () => (
    <Panel className="max-w-xl divide-y">
      {["mira", "jonas", "priya.n"].map((name, index) => (
        <p key={name} className="flex items-center gap-2 px-4 py-3 text-sm">
          <Avatar name={name} />
          <span className="font-medium">{name}</span>
          <TimeAgo seconds={Math.floor(Date.now() / 1000) - 3600 * 5 ** index} className="ml-auto text-muted-foreground" />
        </p>
      ))}
    </Panel>
  ),
};

export const Pills: Story = {
  render: () => (
    <div className="flex gap-1">
      <span className={pillClass(true)}>Conversation</span>
      <span className={pillClass(false)}>Files changed</span>
    </div>
  ),
};

export const Fields: Story = {
  render: () => (
    <div className="max-w-xl space-y-3">
      <SearchInput label="Search repositories" placeholder="Search repositories" />
      <CopyField label="Copy clone URL" value="https://forge.example.com/acme/forge.git" />
      <CopyField multiline label="Copy commands" value={"git clone https://forge.example.com/acme/forge.git\ncd forge"} />
    </div>
  ),
};

export const Feedback: Story = {
  render: () => (
    <div className="max-w-xl space-y-3 text-sm">
      <Notice>Forge is unavailable. Refresh the pull request before submitting an action.</Notice>
      <p>
        Push to <InlineCode>refs/heads/main</InlineCode> to publish.
      </p>
    </div>
  ),
};
