import { Code, ConnectError } from "@connectrpc/connect";
import type { Meta, StoryObj } from "@storybook/react-vite";
import { Route } from "react-router";
import { saveDiffLayout, type DiffLayout } from "@/lib/highlight";
import type { ChangeApi } from "@/api/changes";
import { ChangeState, type Change } from "@/gen/cluster/forge/v1/change_pb";
import type { Repository } from "@/gen/cluster/forge/v1/repository_pb";
import { AppFrame, change, changeApi, never, readOnlyRepository, repository, repositoryRoutes, slow } from "@/stories/fixtures";
import { PullRequest } from "./pull-request";

interface Args {
  tab: "conversation" | "files";
  /** Delay every read, to watch the page settle. */
  slowNetwork?: boolean;
  shown: Change;
  api: Partial<ChangeApi>;
  access: Repository;
}

function Page({ tab, shown, api, access, slowNetwork }: Args) {
  const source = changeApi(api, shown);
  return (
    <AppFrame route={`/acme/forge/pulls/${shown.number}${tab === "files" ? "?tab=files" : ""}`}>
      {repositoryRoutes(<Route path="pulls/:number" element={<PullRequest api={slowNetwork ? slow(source) : source} />} />, access)}
    </AppFrame>
  );
}

const layout = (value: DiffLayout) => () => {
  saveDiffLayout(value);
  return () => saveDiffLayout("unified");
};

const meta = {
  title: "Pages/Pull request",
  component: Page,
  parameters: { layout: "fullscreen" },
  args: { tab: "conversation", shown: change(), api: {}, access: repository },
  argTypes: {
    tab: { control: "inline-radio", options: ["conversation", "files"] },
    shown: { table: { disable: true } },
    api: { table: { disable: true } },
    access: { table: { disable: true } },
  },
} satisfies Meta<typeof Page>;
export default meta;

type Story = StoryObj<typeof meta>;

export const Conversation: Story = {};
export const Files: Story = { name: "Files, unified", args: { tab: "files" }, beforeEach: layout("unified") };
export const FilesSplit: Story = { name: "Files, split", args: { tab: "files" }, beforeEach: layout("split") };
export const Reader: Story = { name: "Read-only access", args: { access: readOnlyRepository } };
export const Merged: Story = { args: { shown: change({ state: ChangeState.LANDED }) } };
export const Closed: Story = { args: { shown: change({ state: ChangeState.CLOSED }) } };
export const NoDescription: Story = {
  name: "No description or reviews",
  args: { shown: change({ body: "", issueLinks: [], dependencyNumbers: [] }), api: { reviews: async () => ({ reviews: [], nextPageToken: "" }) as never } },
};
export const FilesLoading: Story = { name: "Files, loading", args: { tab: "files", api: { compare: never.pending } } };
export const FilesStale: Story = {
  name: "Files, pinned source gone",
  args: { tab: "files", api: { compare: async () => Promise.reject(new ConnectError("ref moved", Code.FailedPrecondition)) } },
};
export const SlowConversation: Story = { name: "Slow network, conversation", args: { slowNetwork: true } };
export const SlowFiles: Story = { name: "Slow network, files", args: { tab: "files", slowNetwork: true } };
export const Unavailable: Story = { args: { api: { get: never.unavailable } } };
