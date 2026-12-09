// SPDX-License-Identifier: AGPL-3.0-or-later

fn main() -> anyhow::Result<()> {
    match looklab_cli::run() {
        Err(error) if error.is::<looklab_cli::VerifiedPartialDelivery>() => std::process::exit(2),
        result => result,
    }
}
