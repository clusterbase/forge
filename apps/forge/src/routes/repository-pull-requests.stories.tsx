import type { Meta, StoryObj } from "@storybook/react-vite";
import { Route } from "react-router";
import type { ChangeApi } from "@/api/changes";
import { AppFrame, changeApi, never, repositoryRoutes } from "@/stories/fixtures";
import { RepositoryPullRequests } from "./repository-pull-requests";

function Page({ api }: { api: Partial<ChangeApi> }) {
  return (
    <AppFrame route="/acme/forge/pulls">
      {repositoryRoutes(<Route path="pulls" element={<RepositoryPullRequests api={changeApi(api)} />} />)}
    </AppFrame>
  );
}

const meta = {
  title: "Pages/Pull requests",
  component: Page,
  parameters: { layout: "fullscreen" },
  args: { api: {} },
  argTypes: { api: { table: { disable: true } } },
} satisfies Meta<typeof Page>;
export default meta;

type Story = StoryObj<typeof meta>;

export const List: Story = {};
export const Empty: Story = { args: { api: { list: async () => ({ changes: [], nextPageToken: "" }) as never } } };
export const Unavailable: Story = { args: { api: { list: never.unavailable } } };
