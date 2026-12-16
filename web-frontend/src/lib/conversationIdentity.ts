/** The persisted identity issued by agent_tool, including rows with no title. */
export function isSubagentSession(conversationId: string): boolean {
  return /^agent_session-[\da-f]{8}-[\da-f]{4}-[\da-f]{4}-[\da-f]{4}-[\da-f]{12}$/i.test(
    conversationId
  );
}
