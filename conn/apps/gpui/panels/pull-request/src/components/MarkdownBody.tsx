import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { isSafeExternalUrl, isSafeMarkdownImageUrl } from "@/lib/prLogic";

interface MarkdownBodyProps {
  content: string;
  onOpenExternal?: (url: string) => void;
  emptyText?: string | null;
  className?: string;
}

export function MarkdownBody({
  content,
  onOpenExternal,
  emptyText = null,
  className = "",
}: MarkdownBodyProps) {
  const trimmed = content.trim();
  if (!trimmed) {
    if (!emptyText) return null;
    return (
      <div className={`pr-markdown ${className}`}>
        <p className="pr-markdown-empty">{emptyText}</p>
      </div>
    );
  }
  return (
    <div className={`pr-markdown ${className}`}>
      <Markdown
        remarkPlugins={[remarkGfm]}
        components={{
          a({ href, children }) {
            const safeUrl = isSafeExternalUrl(href);
            if (!safeUrl) {
              return <span className="pr-muted">{children}</span>;
            }
            return (
              <a
                href={safeUrl}
                onClick={(event) => {
                  event.preventDefault();
                  if (onOpenExternal) {
                    onOpenExternal(safeUrl);
                  }
                }}
              >
                {children}
              </a>
            );
          },
          img({ src, alt }) {
            const safeSrc = isSafeMarkdownImageUrl(src);
            if (!safeSrc) {
              return <span className="pr-markdown-blocked">[image: {alt?.trim() || "blocked"}]</span>;
            }
            return <img src={safeSrc} alt={alt ?? ""} referrerPolicy="no-referrer" loading="lazy" />;
          },
        }}
      >
        {trimmed}
      </Markdown>
    </div>
  );
}
