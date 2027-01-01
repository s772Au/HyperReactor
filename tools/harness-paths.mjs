import { isAbsolute, relative, resolve } from "node:path";

export function normalizeCandidatePath(root, candidate) {
  const input = String(candidate ?? "").replaceAll("\\", "/").replace(/^\.\//, "");
  if (!input || input.startsWith("/") || /^[A-Za-z]:\//.test(input)) {
    throw new Error("candidate path must be repository-relative");
  }
  const absolute = resolve(root, input);
  const normalized = relative(root, absolute).replaceAll("\\", "/");
  if (isAbsolute(normalized) || normalized === ".." || normalized.startsWith("../") || normalized !== input) {
    throw new Error("candidate path escapes the repository root");
  }
  return normalized;
}
