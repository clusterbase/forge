import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { Link } from "react-router";

const EXTERNAL = /^(?:[a-z][a-z0-9+.-]*:|\/\/)/i;

/**
 * Renders repository Markdown. Relative links resolve through `resolve` into
 * in-app source URLs. Images show only their alt text: repository images are
 * private blobs, and a remote image would tell its host who viewed the repository.
 */
export function Markdown({ text, resolve }: { text: string; resolve: (relativePath: string) => string | undefined }) {
  return (
    <div className="markdown">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{
          a: ({ href = "", children }) => {
            if (EXTERNAL.test(href)) return <a href={href} target="_blank" rel="noreferrer">{children}</a>;
            if (href.startsWith("#")) return <a href={href}>{children}</a>;
            const to = resolve(href.replace(/[?#].*$/, ""));
            return to ? <Link to={to}>{children}</Link> : <>{children}</>;
          },
          img: ({ alt }) => <>{alt}</>,
        }}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}
