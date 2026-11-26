import "@testing-library/jest-dom/vitest";

// jsdom has no layout, so observers that only report size changes have nothing to say.
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
};
Element.prototype.scrollIntoView ??= () => undefined;
