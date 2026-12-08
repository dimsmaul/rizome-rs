# Profile: a named selection of nodes. Edited in the GUI or by hand. Committed.
# `revision` is bumped by the engine on every save; a save based on an older
# revision is blocked (same rule as node base hashes).

profile "clinic-basic" {
  revision    = 3
  description = "Billing for single clinics. No login, no contact data."

  features = ["core", "billing", "multi-tenant"]

  # revision 3: added multi-tenant (account.org)
  # revision 2: core + billing
}
