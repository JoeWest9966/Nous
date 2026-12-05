// #161 阶段 3：`searchTools()` 的排序（BM25）。
//
// 移植自上游 durable `src/search.ts` 的 `rankDocuments`（那本身是 coding agent 工具搜索的
// 副本）—— Code Mode 的工具发现语义必须在宿主侧也能独立判定，不能只活在 Rust 侧。
// 语义要点：查询词命中**个数**优先于分数、工具名里的词权重高于正文、`__` 后的本地名全中
// 有加成、查询恰好等于工具名（或 `__` 后缀）时排第一；只对正文做长度归一。

const K1 = 1.2;
const B = 0.75;
const NAME_WEIGHT = 3;
const NAMESPACE_WEIGHT = 0.5;

const wordSegmenter = new Intl.Segmenter(undefined, { granularity: "word" });

const STOP_WORDS = new Set([
  "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it",
  "of", "on", "or", "that", "the", "this", "to", "with",
]);

function stem(term) {
  if (term.length > 4 && term.endsWith("ies")) return `${term.slice(0, -3)}y`;
  if (term.length > 4 && /(ches|shes|sses|xes|zes)$/.test(term)) return term.slice(0, -2);
  if (term.length > 3 && term.endsWith("s") && !term.endsWith("ss")) return term.slice(0, -1);
  return term;
}

/** Unicode 分词 + 标识符边界 + 英文停用词/单数化。 */
export function tokenize(text) {
  const normalized = String(text)
    .normalize("NFC")
    .replace(/([a-z0-9])([A-Z])/g, "$1 $2")
    .replace(/([A-Z]+)([A-Z][a-z])/g, "$1 $2")
    .toLowerCase()
    .replace(/[^\p{L}\p{M}\p{N}]+/gu, " ");
  const words = /^[a-z0-9 ]*$/.test(normalized)
    ? normalized.split(" ")
    : Array.from(wordSegmenter.segment(normalized), (segment) =>
        segment.isWordLike ? segment.segment : "",
      );
  return words
    .filter((word) => word.length > 0 && !STOP_WORDS.has(word))
    .map((word) => (/^[a-z0-9]+$/.test(word) ? stem(word) : word));
}

function normalizeName(name) {
  return String(name)
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_$]/g, "_");
}

function isExactNameQuery(query, name) {
  const normalized = normalizeName(name);
  return normalized === query || normalized.endsWith(`__${query}`);
}

function indexDocument(document) {
  const textCounts = new Map();
  for (const term of tokenize(document.text ?? "")) {
    textCounts.set(term, (textCounts.get(term) ?? 0) + 1);
  }
  const segments = String(document.name).split("__");
  return {
    name: document.name,
    nameTerms: new Set(tokenize(document.name)),
    localNameTerms: [...new Set(tokenize(segments[segments.length - 1]))],
    textCounts,
    textLength: [...textCounts.values()].reduce((sum, count) => sum + count, 0),
    namespaceTerms: new Set(tokenize(document.namespaceText ?? "")),
  };
}

/** `documents` 里最匹配的名字，最好的在前；同分保持文档顺序。 */
export function rankDocuments(query, documents, limit) {
  const queryTerms = new Set(tokenize(query));
  if (queryTerms.size === 0 || documents.length === 0 || limit <= 0) return [];
  const indexed = documents.map(indexDocument);
  const averageLength =
    indexed.reduce((sum, document) => sum + document.textLength, 0) / indexed.length || 1;
  const idf = new Map(
    [...queryTerms].map((term) => {
      const frequency = indexed.filter(
        (document) =>
          document.nameTerms.has(term) ||
          document.textCounts.has(term) ||
          document.namespaceTerms.has(term),
      ).length;
      return [term, Math.log(1 + (indexed.length - frequency + 0.5) / (frequency + 0.5))];
    }),
  );
  const fullNameBonus = [...idf.values()].reduce((sum, value) => sum + value, 0);
  const exactQuery = normalizeName(query);
  const matches = [];
  for (const document of indexed) {
    const norm = K1 * (1 - B + (B * document.textLength) / averageLength);
    let score = 0;
    let covered = 0;
    for (const term of queryTerms) {
      const count = document.textCounts.get(term) ?? 0;
      const weight =
        (document.nameTerms.has(term) ? NAME_WEIGHT : 0) +
        (document.namespaceTerms.has(term) ? NAMESPACE_WEIGHT : 0) +
        (count * (K1 + 1)) / (count + norm);
      if (weight > 0) covered++;
      score += idf.get(term) * weight;
    }
    if (score === 0) continue;
    const local = document.localNameTerms;
    if (local.length > 0 && local.every((term) => queryTerms.has(term))) score += fullNameBonus;
    matches.push({
      name: document.name,
      score,
      covered,
      exact: isExactNameQuery(exactQuery, document.name),
    });
  }
  return matches
    .sort(
      (left, right) =>
        Number(right.exact) - Number(left.exact) ||
        right.covered - left.covered ||
        right.score - left.score,
    )
    .slice(0, limit)
    .map((match) => match.name);
}
