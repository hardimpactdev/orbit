/** `+added −removed` in the lab's mono counts style (`.pr-detail-counts`). */
export function Counts({ added, removed }: { added: number; removed: number }) {
  return (
    <span className="pr-detail-counts">
      <b>+{added}</b>
      <b>−{removed}</b>
    </span>
  );
}
