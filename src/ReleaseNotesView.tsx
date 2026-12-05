import { parseReleaseNotes } from "./releaseNotes";

export function ReleaseNotes({ notes }: { notes: string | null }) {
  const sections = parseReleaseNotes(notes);
  if (sections.length === 0) return null;
  return <details className="release-notes"><summary>What's new</summary><div>
    {sections.map((section, index) => <div key={index}>
      {section.heading && <h3>{section.heading}</h3>}
      <ul>{section.items.map((item, itemIndex) => <li key={itemIndex}>{item}</li>)}</ul>
    </div>)}
  </div></details>;
}
