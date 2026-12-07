// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::data::{self, Load};
use crate::ui;
use leptos::prelude::*;
use looklab_trust::{RecipeLeaderboard, RecipeScore, RecipeScoreStatus, UnassessedRecipeReason};

fn unassessed_label(reason: UnassessedRecipeReason) -> &'static str {
    match reason {
        UnassessedRecipeReason::NoFittedControlResponse => "Unassessed: no fitted control response",
    }
}

#[derive(Clone, Debug, PartialEq)]
enum RowStatus {
    /// Closeness label and its tooltip, when a measurement exists.
    Assessed {
        measured: Option<(String, String)>,
        verifications: usize,
    },
    Unassessed(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
struct RecipeRow {
    recipe: String,
    status: RowStatus,
}

impl RecipeRow {
    fn of(score: &RecipeScore) -> Self {
        let settings = score
            .recipe
            .settings
            .entries()
            .iter()
            .map(|entry| format!("{} {}", entry.key, entry.step.get()))
            .collect::<Vec<_>>()
            .join(", ");
        let status = match score.status {
            RecipeScoreStatus::Unassessed(reason) => {
                RowStatus::Unassessed(unassessed_label(reason))
            }
            RecipeScoreStatus::Assessed => RowStatus::Assessed {
                measured: score.measured_de.and_then(|value| {
                    ui::DeltaE::new(value).map(|difference| {
                        let label = ui::closeness_level(difference).label();
                        let spread = score.measured_sigma.map_or_else(
                            || "; uncertainty not reported".to_owned(),
                            |sigma| format!("; standard deviation {sigma:.2}"),
                        );
                        (
                            format!("{label} (early estimate)"),
                            format!("Measured difference {value:.2}{spread}"),
                        )
                    })
                }),
                verifications: score.n_verifications,
            },
        };
        Self {
            recipe: format!("{} · {settings}", score.recipe.base_sim),
            status,
        }
    }
}

/// Assessed rows in leaderboard order, then unassessed rows, which carry no rank.
fn board_rows(entries: &[RecipeScore]) -> (Vec<RecipeRow>, Vec<RecipeRow>) {
    entries
        .iter()
        .map(RecipeRow::of)
        .partition(|row| matches!(row.status, RowStatus::Assessed { .. }))
}

fn row_view(row: RecipeRow) -> AnyView {
    let status = match row.status {
        RowStatus::Assessed {
            measured,
            verifications,
        } => view! {
            {measured.map(|(label, details)| view! {
                <span title=details tabindex="0">{label}</span>
            })}
            <p>{format!("Checked with {verifications} photos")}</p>
        }
        .into_any(),
        RowStatus::Unassessed(label) => {
            view! { <p><span class="badge muted">{label}</span></p> }.into_any()
        }
    };
    view! {
        <div class="recipe">
            <p>{row.recipe}</p>
            {status}
        </div>
    }
    .into_any()
}

#[component]
pub(crate) fn RecipeSection(
    #[prop(optional)] look: Option<looklab_model::file::Slug>,
    #[prop(optional)] camera: Option<looklab_schema::BodyId>,
) -> impl IntoView {
    let state = RwSignal::new(Load::<Vec<RecipeLeaderboard>>::Loading);
    Effect::new(move |_| {
        wasm_bindgen_futures::spawn_local(async move {
            state.set(match data::recipes().await {
                Ok(boards) => Load::Ready(boards),
                Err(error) => Load::Failed(error),
            });
        });
    });
    view! {
        <section class="recipes">
            <h2>"Recipes others use"</h2>
            {move || match state.get() {
        Load::Loading => ui::loading().into_any(),
        Load::Failed(_) => view! { <p class="muted">"Shared recipes are not available right now. You can still find settings with Get the look."</p> }.into_any(),
        Load::Ready(boards) => {
            let boards = boards.into_iter().filter(|board| look.as_ref().is_none_or(|look| board.look.as_str() == look.as_str()) && camera.as_ref().is_none_or(|camera| &board.body == camera)).collect::<Vec<_>>();
            if boards.is_empty() { return view! { <p>"No verified recipes yet. Check a match with your shots to help others find settings."</p><a href=crate::base::site_url("/match")>"Find settings →"</a> }.into_any(); }
            view! {
                <div class="recipe-grid">
                    {boards.into_iter().map(|board| {
                        let (assessed, unassessed) = board_rows(&board.entries);
                        view! {
                            <article class="panel">
                                <a href=crate::base::site_url(&format!("/match?camera={}&look={}", board.body, board.look))>
                                    "Try these settings on this camera →"
                                </a>
                                {assessed.into_iter().map(row_view).collect_view()}
                                {(!unassessed.is_empty()).then(|| view! {
                                    <h3 class="muted">"Not yet assessed"</h3>
                                    {unassessed.into_iter().map(row_view).collect_view()}
                                })}
                            </article>
                        }
                    }).collect_view()}
                </div>
            }.into_any()
        }
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_trust::{RecipeKey, ScoringMetric, VersionId};

    #[test]
    fn an_unassessed_score_shows_its_label_without_a_number_or_rank() {
        let json = r#"{
            "body": "fujifilm/x-t5", "epoch": 1, "base_sim": "provia",
            "settings": [], "target_look": "velvia"
        }"#;
        let recipe: RecipeKey = serde_json::from_str(json).expect("recipe key");
        let look = VersionId::new(1);
        let unassessed = RecipeScore::unassessed(
            recipe,
            ScoringMetric::RenderedPostClipV1,
            look,
            UnassessedRecipeReason::NoFittedControlResponse,
        );
        let mut measured = unassessed.clone();
        measured.status = RecipeScoreStatus::Assessed;
        measured.predicted_de = Some(4.0);
        measured.measured_de = Some(4.0);
        measured.n_verifications = 3;

        let (assessed, pending) = board_rows(&[unassessed, measured]);
        assert_eq!(assessed.len(), 1);
        assert_eq!(
            pending,
            vec![RecipeRow {
                recipe: "provia · ".to_owned(),
                status: RowStatus::Unassessed("Unassessed: no fitted control response"),
            }]
        );
    }
}
