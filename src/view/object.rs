use gpui::{Context, Entity, Window, div, prelude::*};

use crate::db::{Body, Object, Rows, Section, Sql};
use crate::grid::Grid;
use crate::text::TextField;
use crate::ui::{Status, Work, button, choice, col, count, toolbar};

/// Read-only description of a table, view, function, type or sequence.
pub struct ObjectView {
    db: Sql,
    object: Object,
    sections: Vec<Section>,
    active: usize,
    grid: Entity<Grid>,
    text: Entity<TextField>,
    status: Status,
}

impl Work for ObjectView {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

impl ObjectView {
    pub fn new(db: Sql, object: Object, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let text = cx.new(|cx| {
            let mut field = TextField::code("", cx);
            field.set_read_only(true);
            field
        });
        let mut this = Self {
            db,
            object,
            sections: vec![],
            active: 0,
            grid: cx.new(Grid::new),
            text,
            status: Status::default(),
        };
        this.load(window, cx);
        this
    }

    pub fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (db, object) = (self.db.clone(), self.object.clone());
        let job = async move { db.inspect(&object).await };
        self.work("Loading…", job, window, cx, |this, sections, _, cx| {
            // Stay on the same section, which can have moved.
            let title = this.sections.get(this.active).map(|section| section.title);
            let found = sections.iter().position(|section| Some(section.title) == title);
            this.sections = sections;
            this.show(found.unwrap_or(0), cx);
        });
    }

    fn show(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.active = ix;
        match self.sections.get(ix).map(|section| section.body.clone()) {
            Some(Body::Rows(rows)) => {
                let more = if rows.more { "First " } else { "" };
                self.status.say(format!("{more}{}", count(rows.rows.len(), "rows")));
                self.grid.update(cx, |grid, cx| {
                    // Every section has its own columns, so start from fresh widths.
                    grid.set(Rows::default(), cx);
                    grid.set(rows, cx);
                });
            }
            Some(Body::Text(text)) => {
                self.status.say("");
                self.text.update(cx, |field, cx| field.set_text(text, cx));
            }
            None => self.status.say("Nothing to show"),
        }
        cx.notify();
    }
}

impl Render for ObjectView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let choices = self.sections.iter().enumerate().map(|(ix, section)| {
            choice(ix, section.title, ix == self.active)
                .on_click(cx.listener(move |this, _, _, cx| this.show(ix, cx)))
        });
        let tools = toolbar().children(choices).child(div().flex_1()).child(
            button("reload", "Refresh")
                .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
        );
        let body = match self.sections.get(self.active).map(|section| &section.body) {
            Some(Body::Rows(_)) => Some(self.grid.clone().into_any_element()),
            Some(Body::Text(_)) => Some(self.text.clone().into_any_element()),
            None => None,
        };
        col()
            .size_full()
            .child(tools)
            .child(div().flex_1().min_h_0().children(body))
            .child(self.status.bar())
    }
}
