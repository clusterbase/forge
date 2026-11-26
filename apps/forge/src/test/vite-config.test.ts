import { expect, test } from "vitest";
import { forgeViteConfig } from "../../vite.config";

test("the authenticated development proxy keeps TLS verification enabled", () => {
  const config = forgeViteConfig("https://forge.example.test");
  const proxy = config.server?.proxy;

  expect(proxy).toBeDefined();
  expect(proxy && "/forge.v1" in proxy ? proxy["/forge.v1"] : undefined).not.toHaveProperty(
    "secure",
    false,
  );
});
