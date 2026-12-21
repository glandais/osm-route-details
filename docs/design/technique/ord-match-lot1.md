# Recaler une trace sur le graphe (`POST /v1/router/match`, api 1.19)

Ledger Pédalons `API-317`, mesures : `docs/research/2026-12-21-inverser-moteur-pedalons.md` du dépôt Pédalons (807 traces de
validation, 49 909 km). Sert « Inverser » et « Aller-retour » du planificateur : l'appelant envoie la ligne **déjà dans le
sens voulu**, le service rend une ligne roulable dans ce sens, au plus près de la ligne reçue.

## 1. Contrat

Requête : `polyline` (précision 6), `ride_type`. Champ inconnu refusé, comme `/v1/router/route`. Pas d'en-tête d'équipe.

Réponse : `graph_id`, `polyline` (précision 6), `distance_m`, `offroad_m`, `unpaved` (plages d'indices, règle de
`/v1/router/route`), `flags[]` : `kind`, `from`, `to` (indices de points de `polyline`, bornes comprises), `length_m`,
`added_m`. Triés par `from`. `kind` est une liste ouverte :

- `on_foot` : passage à contresens de 200 m au plus gardé, parce que le contourner coûterait trop ou est impossible (§4).
- `wrong_way` : passage plus long gardé faute de tout chemin légal.
- `off_network` : aucune voie sous la ligne, ou morceaux impossibles à relier ; la portion est **rendue telle que reçue**.
- `detour` : chemin légal nettement plus long ou éloigné (plus de 300 m ajoutés, ou plus de 200 m d'écart à la ligne).

`length_m` : longueur du passage dans la ligne rendue. `added_m` : longueur ajoutée, pour `detour` ; pour `on_foot`, le détour
évité ; absent sinon.

Limites (`capabilities.router.match`) : `enabled`, `points_max` (10 000), `length_m_max` (400 000). Corps de 64 Kio au plus.
Une ligne de moins de deux points distincts, illisible ou hors limites : 400 `invalid_input`, pointeur `/polyline`. Aucun point
dans la couverture : 422 `out_of_coverage`. Aucune arête appariée : 422 `generation_failed`, raison `route_not_matched`.
File pleine, budget dépassé, graphe absent : comme `/v1/router/route`, avec la **même file et le même budget**.

## 2. Appariement (`ord-graph-match::fit`)

Viterbi, sens de circulation **ignorés**. Un point tous les 20 m au plus le long de la ligne simplifiée (Douglas-Peucker 5 m).
Candidats : 8 arêtes au plus, à 15 m au plus (`Near`). Avec `d` la distance au point : émission `(d / 4,5)² / 2` ;
transition `|réseau − ligne| / 5`, distance réseau par un Dijkstra sans sens dans les seules arêtes candidates, plafonné à
`3 × pas + 60 m`. États au-delà de `meilleur + 60` abandonnés. Plus aucun candidat, ou aucune transition : rupture, un
nouveau morceau commence.

Un morceau est une suite d'arêtes entières plus, **au début et à la fin, une position sur une arête** (arête, décalage) :
la ligne rendue commence et finit en face des bouts de la ligne reçue, jamais au carrefour voisin. Un aller-retour sur une arête
de moins de 15 m est du bruit et disparaît ; au-delà il est gardé, **avec son demi-tour au milieu de l'arête** : un passage sur une
arête garde la suite des abscisses des points appariés, et seuls les retours de moins de 15 m sont écartés. Une ligne qui tourne
à 100 m d'un nœud d'une arête de 5 km rend deux jambes de 100 m, pas dix kilomètres ; elle peut tenir tout entière dans une
seule arête (« Aller-retour »). Déterministe : à coût égal, le plus petit identifiant.

L'appariement existant (`matcher::match_geometry`) ne convient pas : il écarte une ligne à plus de 3 m du réseau.

## 3. Raccords

Entre deux morceaux, le plus court chemin légal s'il ne dépasse pas `1,5 × vol d'oiseau + 300 m`, sans drapeau. Sinon la portion
reçue entre les deux positions est rendue telle quelle, drapeau `off_network`. Le raccord doit aussi **ressembler** à la portion
reçue : si celle-ci est plus longue que `1,5 × raccord + 300 m`, ou si un de ses points s'écarte de plus de 200 m du raccord (une
boucle hors réseau qui revient près de son départ, un sentier non cartographié), elle est gardée telle que reçue, `off_network`.
De même avant le premier morceau et après le dernier.

## 4. Contournement

Une arête est interdite si son sens n'est pas ouvert au vélo (`fwd_ok` / `bwd_ok`). Pour chaque suite d'arêtes interdites,
une fenêtre s'étend de `m` mètres de chaque côté (arêtes entières, jamais au-delà des bouts du morceau, **ni au-delà d'un demi-tour de la ligne** ; une boucle de la ligne, c'est-à-dire un
nœud déjà vu, que la marge entamerait reste tout entière hors de la fenêtre : un chemin qui remplacerait la fenêtre couperait le demi-tour
ou la boucle) ; les fenêtres qui se touchent fusionnent. Dijkstra du début à la fin de la fenêtre, sens ouverts seulement. Coût d'une arête : sa longueur ×

- 1 si elle est dans la fenêtre, dans ce sens ;
- 1,2 si tous ses points sont à 40 m au plus de la fenêtre (la chaussée d'en face, l'autre côté du rond-point), 5 sinon ;
- et × 3 de plus si `ViewKind::keep` la refuse pour ce type. **Accès `No` ou `Private` hors de la trace : jamais empruntée.**

Quatre passes, chacune sur le résultat de la précédente : marge et ajout accepté de 30 et 60 m, 100 et 150 m, 300 et 500 m,
600 m sans seuil. Les trois premières refusent un raccord en demi-tour (même arête, sens inverse, à un bout de la fenêtre) et un chemin qui coupe un
morceau de la fenêtre : un point de la fenêtre à plus de 200 m du nouveau chemin (écart inverse, en plus de l'écart du chemin à la
fenêtre). À la dernière passe, cet écart inverse de plus de 200 m est lui aussi un `detour`.

**À pied** : si la fenêtre a 200 m interdits au plus et que le détour ajoute plus de 300 m et plus de trois fois l'interdit, les
trois premières passes la laissent et la dernière, qui voit la plus grande marge, la garde telle quelle ; ses suites interdites
portent `on_foot`. Aucun chemin légal : fenêtre gardée, `on_foot` jusqu'à 200 m interdits (sans `added_m`), `wrong_way` au-delà.
Une fenêtre fermée sur elle-même (début = fin) est coupée en deux à son nœud le plus
éloigné du début qui ne touche pas une arête interdite ; à défaut, gardée comme sans chemin légal.

Un bout de morceau posé au milieu d'une arête interdite se traite comme une source (ou un but) à deux sorties : on ne quitte la
position que dans un sens ouvert.

## 5. Bornes et vie privée

`stop()` est lu à chaque point apparié et tous les 1 024 nœuds d'un Dijkstra. Dijkstra plafonné à `3 × fenêtre + 12 km` de coût.
Rien de la requête n'est journalisé : une ligne avec le type, la bande de longueur, l'issue, la durée et le nombre de drapeaux par
sorte. Métriques `ord_match_duration_seconds`, `ord_match_requests_total`, `ord_match_flags_total`.

## 6. Limites connues

Pas de restrictions de virage ni de barrières (ledger `API-294`). Seuils réglés sur la France, VTT à peine représenté.

## 7. Mesures (21 décembre 2026)

`match-play --every 4 --rest 1` (France, 807 traces réelles inversées, 49 911 km) : longueur +0,48 % (médiane +0,43 %, p99
+3,2 %) ; 0,048 % encore à contresens, toujours signalé ; 14,0 % des traces passent à plus de 200 m de la ligne, 0,5 % à plus de
500 m ; `on_foot` sur 7,8 % des traces, `wrong_way` 2,6 %, `detour` 21 %, `off_network` 29 %. En aller-retour (`--round-trip`),
aucune trace refusée ni tronquée.

**L'index.** `CellIndex` rebâtit des cellules entières : 1,6 s pour 54 km sur le graphe planète, et le budget dépassé à Tokyo.
`LineIndex` ne décode que le couloir de la ligne et rend exactement les mêmes résultats (`match-play --corridor`, sortie
identique hors durées). Service sur la planète, poste de travail chargé par d'autres calculs, `MemoryMax=4G` : 54 km en 0,31 s
(médiane) et 0,54 s au plus à chaud ; Paris, Londres, Tokyo, Milan (30 à 45 km) de 0,27 à 0,54 s ; huit demandes simultanées
servies en 1,5 s ; moins de 10 Mo de mémoire anonyme en plus.
