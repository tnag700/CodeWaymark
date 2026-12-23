//! Deterministic local modularity optimisation on an undirected file graph.
use super::*;

pub(super) fn groups<'a>(graph: &Snapshot<'a>) -> BTreeMap<&'a str, String> {
    let files: Vec<_> = graph.files.keys().copied().collect();
    let ids: BTreeMap<_, _> = files
        .iter()
        .copied()
        .enumerate()
        .map(|(i, f)| (f, i))
        .collect();
    let n = files.len();
    let mut neighbors = vec![BTreeMap::<usize, i64>::new(); n];
    for (i, entry) in graph.files.values().enumerate() {
        for edge in &entry.links {
            let Some(&j) = ids.get(edge.to.file.as_str()) else {
                continue;
            };
            if i == j {
                continue;
            }
            // Cap repeated calls so generated wrappers cannot dominate a cluster.
            let weight = if edge.kind == "calls" { 3 } else { 1 };
            let w = neighbors[i].entry(j).or_default();
            *w = (*w + weight).min(24);
            let sum = *w;
            neighbors[j].insert(i, sum);
        }
    }
    let degree: Vec<i64> = neighbors.iter().map(|links| links.values().sum()).collect();
    let total: i64 = degree.iter().sum();
    let mut volume = degree.clone();
    let mut group: Vec<_> = (0..n).collect();
    for _ in 0..12 {
        let mut moved = false;
        for i in 0..n {
            if degree[i] == 0 {
                continue;
            }
            let current = group[i];
            volume[current] -= degree[i];
            let mut weights = BTreeMap::new();
            for (&j, &weight) in &neighbors[i] {
                *weights.entry(group[j]).or_insert(0i64) += weight;
            }
            let score =
                |c: usize| total * weights.get(&c).copied().unwrap_or(0) - degree[i] * volume[c];
            let mut best = current;
            for &candidate in weights.keys() {
                if score(candidate) > score(best) {
                    best = candidate
                }
            }
            volume[best] += degree[i];
            group[i] = best;
            moved |= best != current;
        }
        if !moved {
            break;
        }
    }
    let mut anchors = BTreeMap::new();
    for (i, &id) in group.iter().enumerate() {
        let internal: i64 = neighbors[i]
            .iter()
            .filter(|(j, _)| group[**j] == id)
            .map(|(_, w)| w)
            .sum();
        let rank = (std::cmp::Reverse(internal), files[i]);
        let anchor = anchors.entry(id).or_insert(rank);
        *anchor = rank.min(*anchor);
    }
    files
        .into_iter()
        .enumerate()
        .map(|(i, file)| {
            let name = if degree[i] == 0 {
                format!("{}/", file.rsplit_once('/').map_or(".", |(dir, _)| dir))
            } else {
                anchors[&group[i]].1.to_owned()
            };
            (file, name)
        })
        .collect()
}
