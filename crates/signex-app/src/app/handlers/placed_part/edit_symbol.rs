//! Edit Symbol (#1262): open the placed part's library component view
//! (`LibraryMessage::OpenComponentRow`) when the part belongs to an open
//! library row, falling back to the Symbol Editor for standalone symbols.

use iced::Task;
use signex_library::{PrimitiveRef, RowId};
use std::path::PathBuf;

use super::{PlacedPart, part_name};
use crate::app::contracts::{Message, ProjectMsg};
use crate::app::state::Signex;
use crate::library::drift::split_lib_id;
use crate::library::messages::LibraryMessage;

impl Signex {
    pub(super) fn edit_part_symbol(&mut self, part: PlacedPart) -> Task<Message> {
        let name = part_name(&part.symbol);
        if let Some((library_path, table, row_id)) = self.component_row_of_placed_part(&part.symbol)
            && self.library.stock_library_root.as_deref() != Some(library_path.as_path())
        {
            let msg = Message::Library(LibraryMessage::OpenComponentRow {
                library_path,
                table,
                row_id,
            });
            if self.interaction_state.acting_window.is_some() {
                return Task::done(msg);
            }
            return self.update(msg);
        }
        let reference = self.symbol_ref_of_placed_part(&part.symbol);
        let Some(reference) = reference else {
            if part.symbol.library_id.is_some() && part.symbol.row_id.is_some() {
                crate::diagnostics::log_warning(format!(
                    "Open the library of {name} to edit its symbol: that library is not open."
                ));
            } else {
                crate::diagnostics::log_warning(format!(
                    "Place {name} from a library part to edit its symbol: it has no library symbol."
                ));
            }
            return Task::none();
        };
        let Some(path) = self.library.primitive_file(&reference, "symbols", "snxsym") else {
            crate::diagnostics::log_warning(format!(
                "Open the library of {name} to edit its symbol: that library is not open."
            ));
            return Task::none();
        };
        // A window cannot open or switch tabs inside its swap: the part is
        // resolved here, against the window's sheet, and the open runs on
        // the main window.
        if self.interaction_state.acting_window.is_some() {
            return Task::done(Message::Project(ProjectMsg::PrimitiveOpenRequested(path)));
        }
        self.handle_open_primitive(path)
    }

    /// Resolve a placed symbol to its open library component row
    /// `(library_path, table, row_id)`, either through `library_id` + `row_id`
    /// or by matching a human-readable `<LibraryName>:<InternalPn>` `lib_id`
    /// against open libraries.
    fn component_row_of_placed_part(
        &self,
        symbol: &signex_types::schematic::Symbol,
    ) -> Option<(PathBuf, String, RowId)> {
        if let Some((library_path, table, row)) = self.row_of_placed_symbol(symbol) {
            return Some((library_path, table, RowId(row.row_id)));
        }
        let (lib_name, part_name) = symbol.lib_id.split_once(':')?;
        let lib = self.library.open_libraries.iter().find(|lib| {
            lib.display_name == lib_name
                || lib.root.file_stem().and_then(|s| s.to_str()) == Some(lib_name)
        })?;
        lib.tables.iter().find_map(|(table, rows)| {
            rows.iter()
                .find(|r| r.internal_pn.as_str() == part_name)
                .map(|r| (lib.root.clone(), table.clone(), RowId(r.row_id)))
        })
    }

    /// Fallback for standalone symbols placed without a component row:
    /// resolve a UUID-pair `lib_id` or a named `<LibraryName>:<SymbolName>`
    /// directly to its [`PrimitiveRef`].
    fn symbol_ref_of_placed_part(
        &self,
        symbol: &signex_types::schematic::Symbol,
    ) -> Option<PrimitiveRef> {
        if let Some((library_id, symbol_id)) = split_lib_id(&symbol.lib_id) {
            return Some(PrimitiveRef::new(library_id, symbol_id));
        }
        let (lib_name, sym_name) = symbol.lib_id.split_once(':')?;
        let lib = self.library.open_libraries.iter().find(|lib| {
            lib.display_name == lib_name
                || lib.root.file_stem().and_then(|s| s.to_str()) == Some(lib_name)
        })?;
        lib.cached_symbols
            .iter()
            .find(|s| s.name == sym_name)
            .map(|s| PrimitiveRef::new(lib.library_id, s.uuid))
    }
}
