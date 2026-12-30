import { evaluateCopy, type Copy } from "./book_quality";

export type Sample = Copy & { key: string };
export type Label = "clear" | "revise" | "unsure";
export type Vote = { label: Label; reason: string };
export type Judgment = Sample & Vote;

export function validVote(value: unknown): value is Vote {
  if (!value || typeof value !== "object") return false;
  const { label, reason } = value as Vote;
  return ["clear", "revise", "unsure"].includes(label) && typeof reason === "string" &&
    reason.length <= 500 && (label !== "revise" || !!reason.trim());
}

// Labels are never included in the evaluator input. Abstentions are reported
// separately, and a zero denominator is not a perfect score.
export function assess(rows: Judgment[]) {
  const keys = new Set<string>();
  const result = rows.map(row => {
    if (!validVote(row) || !row.key || keys.has(row.key)) throw Error("无效或重复的试读记录");
    keys.add(row.key);
    const { title, question, goal } = row;
    const issues = evaluateCopy({ title, question, goal });
    const kind = row.label === "unsure" ? "unsure" : row.label === "revise"
      ? issues.length ? "hit" : "miss" : issues.length ? "extra" : "clear";
    return { ...row, issues, kind };
  });
  const count = (kind: string) => result.filter(r => r.kind === kind).length;
  const hit = count("hit"), miss = count("miss"), extra = count("extra");
  return { result, hit, miss, extra, clear: count("clear"), unsure: count("unsure"),
    recall: hit + miss ? hit / (hit + miss) : null,
    precision: hit + extra ? hit / (hit + extra) : null };
}

// Accept only the exported trial format. Never accept predictions from the file.
export function readTrial(raw: unknown): Judgment[] {
  const shape = (x: unknown, fields: string[]) => !!x && typeof x === "object" &&
    Object.keys(x).length === fields.length && fields.every(f => Object.hasOwn(x, f));
  const file = raw as { version: number; rows: Judgment[] };
  if (!shape(file, ["version", "rows"]) || file.version !== 1 || !Array.isArray(file.rows) ||
      !file.rows.length || file.rows.some(r => !shape(r, ["key","title","question","goal","label","reason"]) ||
        !validVote(r) || ![r.key, r.title, r.question, r.goal].every(v => typeof v === "string") ||
        !r.key.trim() || !r.title.trim() || !r.question.trim()))
    throw Error("试读文件格式不符");
  return file.rows;
}
