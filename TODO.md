# Aura UI progression

## Lot 1 — Conversation layout
- [x] Implement and publish the compact conversation rendering.
- [x] Run remote validation and provide preview binaries.

## Lot 2 — Sidebar and frameless panels
- [x] Implement one `Spaces` and one `Rooms` heading without changing room order or selection.
- [x] Thin the frameless separator and remove the duplicate room title.
- [x] Commit and push to `ui-neovim` (`02c951e`).
- [x] Pass focused GitHub Actions tests and release build: [run 51189887756](https://github.com/Nawal-alao/aura/actions/runs/51189887756).
- [x] Download the artifact and replace `aura`, `aura-daemon`, and `aura-tui` in `~/.cargo/bin`; verified the installed binaries against the artifact hashes.
- [x] Receive visual approval for the new rendering.

## Notes
- No local compilation; builds and tests run through GitHub Actions.
- A full `cargo test -p aura-matrix-tui` attempt reported 460 passing and 11 failures in composer, help, and search tests, outside the files changed for Lot 2. The workflow currently runs the focused rendering regressions.

## Historique, espaces et ordre de la sidebar
- [x] Ajouter la pagination à cinq messages du haut, son spinner, le maintien de la position de lecture, l’état d’échec réessayable et le marqueur de début.
- [x] Empêcher l’ouverture des espaces comme salons; réutiliser le pliage existant et gérer chevrons, non-lus, onglets et zone de saisie.
- [x] Trier les espaces et leurs enfants, séparer les salons racine et préserver le cap ainsi que la sélection.
- [x] Ajouter les tests de régression et pousser les changements sur `ui-neovim` (`237e66a`, `b530329`, `783398f`).
- [ ] Valider les tests ciblés et le build release dans GitHub Actions : [run 51207870200](https://github.com/Nawal-alao/aura/actions/runs/51207870200) a passé les régressions de rendu, puis échoué sur un test qui prenait la ligne de statut (contenant aussi le nom de l’espace) pour sa ligne de sidebar. Le test cible désormais la ligne du chevron plié.
- [ ] Après validation, indiquer comment redémarrer le daemon.

Les deux premiers runs ont détecté des erreurs de compilation dans les nouveaux tests; elles ont été corrigées et poussées. Aucun test local n’a été lancé, conformément à la validation demandée via GitHub Actions.
