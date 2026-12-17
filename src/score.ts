/**
 * Lead quality score (0–100) with short reasons.
 *
 * The score uses only values that are already stored. It never guesses a
 * missing field, and it is not part of the exported columns.
 */
import type { AuthorRecord } from "./types";
import { txt } from "./text";

export interface LeadScore {
  score: number;
  label: "strong" | "ok" | "weak" | "empty";
  reasons: string[];
}

function evidenceFound(raw: string | undefined, field: string): boolean {
  try {
    const parsed = JSON.parse(raw || "{}") as Record<string, { status?: string }>;
    return parsed[field]?.status === "found";
  } catch {
    return false;
  }
}

export function leadScore(record: AuthorRecord): LeadScore {
  let score = 0;
  const reasons: string[] = [];

  const email = txt(record.email).trim();
  const phone = txt(record.phone).trim();
  const website = txt(record.website_url).trim();
  const book = txt(record.book_title).trim();
  const country = txt(record.country).trim().toUpperCase();
  const socials = txt(record.web_profiles).trim();

  if (email) {
    score += 35;
    reasons.push("email found");
  }
  if (phone) {
    score += 25;
    reasons.push("phone found");
  }
  if (website) {
    score += 15;
    reasons.push("website found");
  }
  if (book) {
    score += 10;
    reasons.push("book listed");
  }
  if (country === "USA" || country === "UK") {
    score += 10;
    reasons.push(`country ${country}`);
  }
  if (socials) {
    score += 5;
    reasons.push("social profile");
  }
  if (evidenceFound(record.field_evidence, "email") || evidenceFound(record.field_evidence, "phone")) {
    score += 5;
    reasons.push("evidence checked");
  }
  if (record.review_status === "done") {
    score += 5;
    reasons.push("reviewed");
  }

  const capped = Math.min(100, score);
  const label: LeadScore["label"] =
    capped >= 70 ? "strong" : capped >= 40 ? "ok" : capped > 0 ? "weak" : "empty";
  if (reasons.length === 0) reasons.push("no contact data");
  return { score: capped, label, reasons };
}

/** Sorting helper: highest score first. */
export function byScoreDesc(a: AuthorRecord, b: AuthorRecord): number {
  return leadScore(b).score - leadScore(a).score;
}
