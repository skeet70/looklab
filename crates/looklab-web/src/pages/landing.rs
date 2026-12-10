// SPDX-License-Identifier: AGPL-3.0-or-later

use super::looks::{CatalogAvailability, cards, photo};
use crate::data::{self, Load};
use crate::ui;
use leptos::prelude::*;
use looklab_publish::{PreparedScene, SiteIndex};
use std::sync::Arc;

/// What the home page can offer from the published catalog.
#[derive(Clone, Debug)]
enum HomeReady {
    Choices {
        index: Box<SiteIndex>,
        scene: Arc<PreparedScene>,
    },
    NoPublishedLooks,
}

#[component]
pub fn Landing() -> impl IntoView {
    let state = RwSignal::new(Load::<HomeReady>::Loading);
    Effect::new(move |_| {
        wasm_bindgen_futures::spawn_local(async move {
            let loaded = async {
                let index = data::index().await?;
                if CatalogAvailability::of(&index) == CatalogAvailability::NoPublishedLooks {
                    return Ok(HomeReady::NoPublishedLooks);
                }
                Ok(HomeReady::Choices {
                    index: Box::new(index),
                    scene: photo().await?,
                })
            }
            .await;
            state.set(match loaded {
                Ok(ready) => Load::Ready(ready),
                Err(error) => Load::Failed(error),
            });
        });
    });
    view! {
        <section class="home-heading">
            <p class="eyebrow">"A spectrum of styles. Your camera."</p>
            <h1>{move || match state.get() {
                Load::Ready(HomeReady::NoPublishedLooks) => "Camera looks, measured from photos shared by the people who shoot them.",
                _ => "See a camera's look on a sample photo, then get it on your camera.",
            }}</h1>
        </section>
        {move || match state.get() {
            Load::Loading => ui::loading().into_any(),
            Load::Failed(error) => ui::failure(&error).into_any(),
            Load::Ready(HomeReady::NoPublishedLooks) => {
                crate::prefetch::route_rendered();
                ui::no_published_looks().into_any()
            }
            Load::Ready(HomeReady::Choices { index, scene }) => view! { <HomeChoices index=*index scene/> }.into_any(),
        }}
        <Show when=move || state.with(|state| !matches!(state, Load::Ready(HomeReady::NoPublishedLooks)))>
            <section class="home-help"><div><h2>"Where the looks come from"</h2><p>"Built-in looks are measured from RAW and JPEG pairs that people share. About a minute with photos you already have."</p><p>"Custom looks are .cube LUTs that people made and share. " <a href=crate::base::site_url("/community/propose?kind=lut_look")>"Add a custom look"</a></p></div><a class="button" href=crate::base::site_url("/contribute")>"Help build looks"</a></section>
        </Show>
        <section class="home-developers"><p>"Building camera firmware? Your firmware can load these looks from a card file."</p><a href=crate::base::site_url("/developers")>"For developers →"</a></section>
    }
}

#[component]
fn HomeChoices(index: SiteIndex, scene: Arc<PreparedScene>) -> impl IntoView {
    let items = RwSignal::new(cards(&index, None));
    let camera = RwSignal::new(None::<looklab_schema::BodyId>);
    let initial_items = items.get_untracked();
    let look = RwSignal::new(None::<looklab_model::file::Slug>);
    let look_names = initial_items
        .iter()
        .map(|item| (item.slug.clone(), item.name.clone()))
        .collect::<Vec<_>>();
    let look_label = Signal::derive(move || {
        look.get()
            .and_then(|slug| {
                look_names
                    .iter()
                    .find(|(id, _)| *id == slug)
                    .map(|(_, name)| name.clone())
            })
            .unwrap_or_else(|| "Choose a look".to_owned())
    });
    let show_reference_labels = index.reference_preview.is_some();
    let initial_right = if index.reference_preview.is_some() {
        initial_items.first()
    } else {
        initial_items.get(1).or_else(|| initial_items.first())
    };
    let right = RwSignal::new(initial_right.cloned());
    let preview = RwSignal::new(Load::<(Arc<Vec<u8>>, Arc<Vec<u8>>, String, String)>::Loading);
    let first = initial_items.first().cloned();
    let index_for_evidence = index.clone();
    Effect::new(move |_| {
        let index = index_for_evidence.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let Some(wanted) = data::wanted_optional().await else {
                return;
            };
            items.update(|items| {
                for item in items.iter_mut() {
                    item.evidence = data::missing_captures(&wanted, &index, item.slug.as_str());
                }
            });
        });
    });
    let generation = RwSignal::new(0_u32);
    Effect::new(move |_| {
        let first = first.clone();
        let right = right.get();
        let mine = generation.get_untracked() + 1;
        generation.set(mine);
        wasm_bindgen_futures::spawn_local(async move {
            let result = async {
                let b = right.ok_or_else(|| "Choose a look.".to_owned())?;
                let (a_lut, a_name) = match data::reference_preview().await? {
                    Some(lut) => (lut, "Neutral".to_owned()),
                    None => {
                        let a = first.ok_or_else(|| "No looks published yet.".to_owned())?;
                        (
                            data::preview(a.slug.as_str(), a.version.as_str()).await?,
                            a.name,
                        )
                    }
                };
                Ok((
                    a_lut,
                    data::preview(b.slug.as_str(), b.version.as_str()).await?,
                    a_name,
                    b.name,
                ))
            }
            .await;
            if generation.get_untracked() != mine {
                return;
            }
            preview.set(match result {
                Ok(value) => Load::Ready(value),
                Err(error) => Load::Failed(error),
            });
        });
    });
    let hero_scene = RwSignal::new(scene.clone());
    let hero_name = scene.scene.name.to_string();
    let upgrade_started = StoredValue::new(false);
    let gallery_ready = RwSignal::new(false);
    Effect::new(move |_| {
        if preview.with(|state| matches!(state, Load::Failed(_))) {
            gallery_ready.set(true);
            return;
        }
        if !preview.with(|state| matches!(state, Load::Ready(_))) || upgrade_started.get_value() {
            return;
        }
        upgrade_started.set_value(true);
        let name = hero_name.clone();
        wasm_bindgen_futures::spawn_local(async move {
            ui::paint_browser().await;
            gallery_ready.set(true);
            if let Ok(photo) = data::scene(&name).await {
                hero_scene.set(Arc::new(photo));
            }
        });
    });
    let picker_scene = scene.clone();
    let picker_items = items.get_untracked();
    let chips = items.get_untracked();
    view! {
        <section class="home-preview">
            {move || match preview.get() {
                Load::Ready((a, b, an, bn)) => view! {
                    <div class="home-preview-labels" hidden=!show_reference_labels>
                        <span>{an.clone()}</span>
                        <span>{bn.clone()}</span>
                    </div>
                    <ui::Viewer lut_a=Signal::stored(a) lut_b=Signal::stored(b)
                        scene=Signal::derive(move || hero_scene.get()) label_a=an label_b=bn controls=false/>
                }.into_any(),
                Load::Failed(error) => ui::failure(&error).into_any(),
                Load::Loading => ui::loading().into_any(),
            }}
            <div class="look-chips" aria-label="Preview a look">
                {chips.into_iter().map(|item| {
                    let selected = item.slug.clone();
                    view! {
                        <button type="button"
                            aria-pressed=move || right.get().is_some_and(|item| item.slug == selected).to_string()
                            on:click=move |_| right.set(Some(item.clone()))>
                            {item.name.clone()}
                        </button>
                    }
                }).collect_view()}
            </div>
        </section>
        <section class="home-picker"><h2>"Choose your camera and a look"</h2><div class="home-picker-grid">
            <ui::CameraPicker cameras=index.bodies selected=camera label="What do you shoot?".to_owned()/>
            <div><p class="field-label">"Which look?"</p><ui::LookPicker items=picker_items scene=picker_scene on_select=Callback::new(move |item: ui::LookCardItem| look.set(Some(item.slug))) label=look_label/></div>
            <a class="button" href=move || {
                let query = [
                    camera.get().map(|id| format!("camera={id}")),
                    look.get().map(|slug| format!("look={slug}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("&");
                crate::base::site_url(&if query.is_empty() { "/match".to_owned() } else { format!("/match?{query}") })
            }>"Continue →"</a>
        </div></section>
        <section>
            <div class="section-heading">
                <h2>"Every look, on the same photo"</h2>
                <a href=crate::base::site_url("/looks")>"All looks →"</a>
            </div>
            <div class="look-gallery">
                <Show when=move || gallery_ready.get()>
                    {items.get().into_iter().map(|item| view! {
                        <super::looks::CharacterCard item scene=scene.clone()/>
                    }).collect_view()}
                </Show>
            </div>
        </section>
    }
}
