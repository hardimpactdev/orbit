// A long list in a card scrolls in it, so what follows stays near. It fades out where there is more to show, as
// the board's lanes do.
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";

export function Scroller({ children }: { children: ReactNode }) {
  const box = useRef<HTMLDivElement>(null);
  const [more, setMore] = useState(false);
  const look = () => {
    const at = box.current!;
    setMore(at.scrollHeight - at.scrollTop - at.clientHeight > 4);
  };
  // Again when the list or its width changes
  useLayoutEffect(() => {
    const observer = new ResizeObserver(look);
    for (const element of [box.current!, ...box.current!.children]) observer.observe(element);
    return () => observer.disconnect();
  }, []);
  return (
    <div ref={box} className="mcx-instances-scroll" data-more={more || undefined} onScroll={look}>
      {children}
    </div>
  );
}
