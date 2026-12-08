profile "clinic-pro" {
  revision    = 5
  extends     = "clinic-basic"     # gets everything clinic-basic gets, including future edits
  description = "Clinics with login, contact data, audit and document search."

  features = ["onboarding", "profile", "audit", "ai"]

  # Shared node with no feature label: selected explicitly.
  # Allowed because org (clinic-basic), email (onboarding) and phone (profile) are all in.
  nodes = ["view:public.account_view"]
}
