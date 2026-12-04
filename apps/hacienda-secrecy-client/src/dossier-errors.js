export function isDossierCapacityError(error) {
  const detail = typeof error === "string" ? error : error?.message;
  return detail?.startsWith(
    "Dossier inventory has insufficient encrypted space",
  );
}

export function isDossierVaultBusyError(error) {
  const detail = typeof error === "string" ? error : error?.message;
  return detail?.startsWith("Dossier vault is busy");
}
