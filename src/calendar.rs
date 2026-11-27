use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDate};
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Align, Box as GtkBox, Image, Label, Orientation};

const STRIP_DAYS: i64 = 5;
const TODAY_OFFSET: i64 = 2; // today sits at index 2 (middle of 5)

pub fn build_strip() -> GtkBox {
    let root = GtkBox::new(Orientation::Vertical, 6);
    root.add_css_class("calendar-strip");

    let header = GtkBox::new(Orientation::Horizontal, 12);
    header.set_halign(Align::Fill);
    header.set_hexpand(true);

    let month_label = Label::new(None);
    month_label.add_css_class("calendar-month");
    month_label.set_halign(Align::Start);
    month_label.set_xalign(0.0);

    let days_row = GtkBox::new(Orientation::Horizontal, 4);
    days_row.add_css_class("calendar-days");
    days_row.set_halign(Align::End);
    days_row.set_hexpand(true);

    let mut day_cells: Vec<DayCell> = Vec::with_capacity(STRIP_DAYS as usize);
    for _ in 0..STRIP_DAYS {
        let cell = DayCell::new();
        days_row.append(&cell.root);
        day_cells.push(cell);
    }

    header.append(&month_label);
    header.append(&days_row);

    let summary = GtkBox::new(Orientation::Horizontal, 8);
    summary.add_css_class("today-summary");
    summary.set_halign(Align::End);
    summary.set_margin_top(2);

    let cal_icon = Image::from_icon_name("x-office-calendar-symbolic");
    cal_icon.add_css_class("today-icon");
    cal_icon.set_pixel_size(14);
    let summary_label = Label::new(Some("Nothing for today"));
    summary_label.add_css_class("today-label");
    summary.append(&cal_icon);
    summary.append(&summary_label);

    root.append(&header);
    root.append(&summary);

    refresh(&month_label, &day_cells);
    let m = month_label.clone();
    let cells = day_cells.clone();
    glib::timeout_add_seconds_local(60, move || {
        refresh(&m, &cells);
        glib::ControlFlow::Continue
    });

    root
}

#[derive(Clone)]
struct DayCell {
    root: GtkBox,
    name: Label,
    num: Label,
}

impl DayCell {
    fn new() -> Self {
        let root = GtkBox::new(Orientation::Vertical, 2);
        root.add_css_class("day-cell");
        root.set_halign(Align::Center);
        root.set_size_request(26, -1);

        let name = Label::new(None);
        name.add_css_class("day-name");
        name.set_halign(Align::Center);

        let num = Label::new(None);
        num.add_css_class("day-num");
        num.set_halign(Align::Center);

        root.append(&name);
        root.append(&num);
        Self { root, name, num }
    }

    fn set(&self, date: NaiveDate, is_today: bool) {
        let weekday_short = match date.weekday() {
            chrono::Weekday::Mon => "M",
            chrono::Weekday::Tue => "T",
            chrono::Weekday::Wed => "W",
            chrono::Weekday::Thu => "T",
            chrono::Weekday::Fri => "F",
            chrono::Weekday::Sat => "S",
            chrono::Weekday::Sun => "S",
        };
        let weekday_full = match date.weekday() {
            chrono::Weekday::Mon => "MON",
            chrono::Weekday::Tue => "TUE",
            chrono::Weekday::Wed => "WED",
            chrono::Weekday::Thu => "THU",
            chrono::Weekday::Fri => "FRI",
            chrono::Weekday::Sat => "SAT",
            chrono::Weekday::Sun => "SUN",
        };
        if is_today {
            self.name.set_text(weekday_full);
            self.root.add_css_class("day-cell-today");
            self.name.add_css_class("day-name-today");
            self.num.add_css_class("day-num-today");
        } else {
            self.name.set_text(weekday_short);
            self.root.remove_css_class("day-cell-today");
            self.name.remove_css_class("day-name-today");
            self.num.remove_css_class("day-num-today");
        }
        self.num.set_text(&format!("{:02}", date.day()));
    }
}

fn refresh(month_label: &Label, cells: &[DayCell]) {
    let today = Local::now().date_naive();
    month_label.set_text(&today.format("%B").to_string());
    for (i, cell) in cells.iter().enumerate() {
        let offset = i as i64 - TODAY_OFFSET;
        let date = today + ChronoDuration::days(offset);
        cell.set(date, offset == 0);
    }
}
