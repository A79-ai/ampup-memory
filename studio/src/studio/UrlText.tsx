import { urlPieces } from "./urls";

/** Text with each URL in it as a short chip (`gist · LLM_UI_SMELLS.md`), linked to the URL, the whole of it in its
 * title. `link: false` for text inside a button or a link already, where a link can't be. */
export function UrlText({ text, link = true }: { text: string; link?: boolean }) {
  return (
    <>
      {urlPieces(text).map((p, i) => {
        if (typeof p === "string") return p;
        const inner = (
          <>
            {p.short.file ? (
              <>
                <span className="tr-url-host">{p.short.host}</span>
                <span className="mono">{p.short.file}</span>
              </>
            ) : (
              <span className="tr-url-host">{p.short.host}</span>
            )}
          </>
        );
        return link ? (
          <a key={i} className="tr-url" href={p.url} title={p.url} target="_blank" rel="noreferrer">
            {inner}
          </a>
        ) : (
          <span key={i} className="tr-url" title={p.url}>
            {inner}
          </span>
        );
      })}
    </>
  );
}
