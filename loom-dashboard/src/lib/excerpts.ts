/**
 * Paragraphs of an episode most likely to back a fact: those naming both the
 * subject and the object, else those naming either one. Empty if neither
 * name appears, which happens when the text uses an alias.
 */
export function findExcerpts(content: string, subject: string, object: string, max = 3): string[] {
  const paragraphs = content.split(/\n\s*\n/).filter((p) => p.trim() !== '');
  const names = [subject.toLowerCase(), object.toLowerCase()];
  const hits = (p: string) => names.filter((n) => p.toLowerCase().includes(n)).length;
  const both = paragraphs.filter((p) => hits(p) === 2);
  return (both.length > 0 ? both : paragraphs.filter((p) => hits(p) === 1)).slice(0, max);
}
