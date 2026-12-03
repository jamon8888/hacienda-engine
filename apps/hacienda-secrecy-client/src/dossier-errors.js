export function isDossierCapacityError(error) {
  const detail = typeof error === "string" ? error : error?.message;
  return detail?.startsWith(
    "Dossier inventory has insufficient encrypted space",
  );
}
