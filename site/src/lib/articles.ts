// Dates and bylines for articles (src/content/docs/docs/articles/). Dates are calendar days, so they
// are written in UTC: "2026-12-14" shows as 14 December 2026 wherever the site is built.
import { getCollection } from 'astro:content';

const format = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'long', year: 'numeric', timeZone: 'UTC' });

export const showDate = (date: Date) => format.format(date);
export const isoDate = (date: Date) => date.toISOString().slice(0, 10);

/** Every published article, newest first. The site links to the articles only when there is one. */
export const publishedArticles = async () =>
  (
    await getCollection(
      'docs',
      (e) => e.id.startsWith('docs/articles/') && !e.data.draft,
    )
  ).sort((a, b) => (b.data.date?.getTime() ?? 0) - (a.data.date?.getTime() ?? 0) || a.id.localeCompare(b.id));
