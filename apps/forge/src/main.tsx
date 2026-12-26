import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./app";
import { BrowserAuth, localIssuer, type ForgeWebConfig } from "./auth/browser-auth";
import "./styles/global.css";

function followSystemTheme() {
  const query = window.matchMedia("(prefers-color-scheme: dark)");
  const apply = () => document.documentElement.classList.toggle("dark", query.matches);
  apply();
  query.addEventListener("change", apply);
}

async function bootstrap() {
  followSystemTheme();
  const response = await fetch("/app-config.json", { headers: { accept: "application/json" } });
  if (!response.ok) throw new Error("Forge web configuration is unavailable");
  const config = validateConfig(await response.json());
  const auth = new BrowserAuth(config);
  void auth.restore();
  const root = document.getElementById("root");
  if (!root) throw new Error("Forge root element is missing");
  createRoot(root).render(
    <StrictMode>
      <App auth={auth} />
    </StrictMode>,
  );
}

function validateConfig(value: unknown): ForgeWebConfig {
  if (
    typeof value !== "object" ||
    value === null ||
    typeof (value as Record<string, unknown>).oauthIssuer !== "string" ||
    typeof (value as Record<string, unknown>).oauthAudience !== "string" ||
    typeof (value as Record<string, unknown>).oauthClientId !== "string"
  ) {
    throw new Error("Forge web configuration is invalid");
  }
  const config = value as ForgeWebConfig;
  const issuer = new URL(config.oauthIssuer);
  if ((issuer.protocol !== "https:" && !localIssuer(issuer)) ||
      !config.oauthClientId || !config.oauthAudience) {
    throw new Error("Forge web configuration is invalid");
  }
  return config;
}

void bootstrap().catch(() => {
  const root = document.getElementById("root");
  if (root) root.textContent = "Forge could not start. Please reload and try again.";
});
