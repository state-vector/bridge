type Gauge = "confidence" | "risk" | "context";

const CAUTION_THRESHOLDS: Record<Gauge, number> = {
  confidence: 70,
  risk: 30,
  context: 20,
};

export function ProgressPercentage({ value, gauge, title, className = "" }: {
  value?: number; gauge: Gauge; title?: string; className?: string;
}) {
  let tone = "";
  if (value != null) {
    const caution = CAUTION_THRESHOLDS[gauge];
    tone = gauge === "confidence"
      ? value >= caution ? "pos" : value >= 40 ? "warn" : "bad"
      : value < caution ? "pos" : value < 50 ? "warn" : "bad";
  }
  return <span className={[className, "top-num", tone].filter(Boolean).join(" ")} title={title}>{value == null ? "—" : value + "%"}</span>;
}

export function CompletionBar({ value }: { value?: number }) {
  const fill = Math.max(0, Math.min(100, value ?? 0));
  return (
    <>
      <span className="top-bar" aria-hidden="true"><span className="top-bar-fill" style={{ width: fill + "%" }} /></span>
      <span className="top-bar-label top-num num-comp">{value == null ? "—" : value + "%"}</span>
    </>
  );
}
