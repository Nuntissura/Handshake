// Tells in lines of JSON what the runner of Node.js reports.
const errorOf = (error) => {
  // The runner wraps what the test threw.
  const cause = error?.cause ?? error;
  const text = (value) => (value === undefined ? undefined : typeof value === "string" ? value : JSON.stringify(value));
  const isCompared = cause?.code === "ERR_ASSERTION";
  return {
    text: String(cause?.message ?? cause ?? error?.message),
    stack: cause?.stack,
    expected: isCompared ? text(cause.expected) : undefined,
    actual: isCompared ? text(cause.actual) : undefined,
  };
};

export default async function* (source) {
  for await (const { type, data } of source) {
    const event = { type, file: data.file, name: data.name, nesting: data.nesting, line: data.line };
    if (type === "test:pass" || type === "test:fail") {
      event.took = data.details?.duration_ms;
      event.skipped = data.skip !== undefined || (data.todo !== undefined && type === "test:fail");
      event.group = data.details?.type === "suite";
      // A group fails only because of what is in it.
      event.inside = data.details?.error?.failureType === "subtestsFailed";
      if (type === "test:fail") event.error = errorOf(data.details?.error);
    } else if (type !== "test:start") {
      continue;
    }
    yield JSON.stringify(event) + "\n";
  }
}
