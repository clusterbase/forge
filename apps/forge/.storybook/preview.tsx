import type { Preview } from "@storybook/react-vite";
import { useEffect } from "react";
import "../src/styles/global.css";

type Theme = "dark" | "light";

/** The app follows the system theme through this class; here the toolbar drives it. */
const applyTheme = (theme: Theme) => void document.documentElement.classList.toggle("dark", theme === "dark");

const preview: Preview = {
  globalTypes: {
    theme: {
      description: "Colour theme",
      toolbar: { title: "Theme", icon: "mirror", items: ["dark", "light"], dynamicTitle: true },
    },
  },
  initialGlobals: { theme: "dark" },
  parameters: {
    layout: "centered",
    controls: { expanded: true },
    options: {
      storySort: { order: ["Overview", "Foundations", "Components", "Pages"] },
    },
  },
  decorators: [
    (Story, { globals }) => {
      useEffect(() => applyTheme(globals.theme), [globals.theme]);
      return (
        <div className="bg-background text-foreground">
          <Story />
        </div>
      );
    },
  ],
};

export default preview;
