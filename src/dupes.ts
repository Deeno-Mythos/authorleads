/**
 * Duplicate groups across runs.
 *
 * Two records group together when they share a normalised name + book title,
 * an email address, or (with at least 10 digits) a phone number.
 */
import type { AuthorRecord } from "./types";
import { txt } from "./text";

export interface DuplicateGroup {
  key: string;
  label: string;
  records: AuthorRecord[];
}

function norm(value: string | null | undefined): string {
  return txt(value)
    .toLowerCase()
    .replace(/[^a-z0-9 ]+/g, " ")
    .replace(/\s+/g, " ")
    .trim();
}

export function duplicateGroups(rows: AuthorRecord[]): DuplicateGroup[] {
  const groups = new Map<string, AuthorRecord[]>();
  const add = (key: string, record: AuthorRecord) => {
    const list = groups.get(key) || [];
    if (!list.some((r) => r.source_url === record.source_url)) list.push(record);
    groups.set(key, list);
  };

  for (const record of rows) {
    const name = norm(record.name);
    const book = norm(record.book_title);
    if (name.length >= 3) add(`name:${name}|${book}`, record);
    const email = txt(record.email).trim().toLowerCase();
    if (email) add(`email:${email}`, record);
    const phone = txt(record.phone).replace(/\D/g, "");
    if (phone.length >= 10) add(`phone:${phone}`, record);
  }

  const out: DuplicateGroup[] = [];
  const seen = new Set<string>();
  for (const [key, list] of groups) {
    if (list.length < 2) continue;
    const signature = list
      .map((r) => r.source_url)
      .sort()
      .join("|");
    if (seen.has(signature)) continue;
    seen.add(signature);
    const first = list[0];
    out.push({
      key,
      label: txt(first.name) || txt(first.handle) || txt(first.source_url) || key,
      records: list,
    });
  }
  out.sort((a, b) => b.records.length - a.records.length);
  return out;
}
