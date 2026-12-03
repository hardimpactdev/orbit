alias Plausible.{Auth, Repo, Sites}

case (fn ->
        email = System.fetch_env!("FIXTURE_EMAIL")
        password = System.fetch_env!("FIXTURE_PASSWORD")
        key = System.fetch_env!("FIXTURE_STATS_KEY")

        changes =
          Auth.User.new(%{
            email: email,
            name: "Analytics proof",
            password: password,
            password_confirmation: password
          })
          |> Ecto.Changeset.put_change(:email_verified, true)

        with {:ok, user} <- Repo.insert(changes),
             {:ok, %{site: site, create_team: team}} <-
               Sites.create(user, %{domain: "shop.fixture.test", timezone: "Europe/Amsterdam"}),
             {:ok, _stats_key} <- Auth.create_stats_api_key(user, team, "Analytics proof", key) do
          site.domain == "shop.fixture.test"
        else
          _ -> false
        end
      end).() do
  true -> IO.puts("provider seeded")
  false -> raise "provider seed failed"
end
