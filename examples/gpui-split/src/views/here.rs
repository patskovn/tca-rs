/// An element's id, made of where in the code the element is made: the
/// file, the line and the column. So ids need no names thinking up, and no
/// two places can share one by mistake.
///
/// ```rust ignore
/// Button::new(here!())
/// ```
///
/// A place that makes more than one element in a frame, a row of a list
/// say, gives the same id each time. There, say which one it is:
///
/// ```rust ignore
/// Checkbox::new(here!(todo.id))
/// ```
///
/// What a test finds an element by stays a name (`named`): a line
/// number moves whenever the file is edited.
macro_rules! here {
    () => {
        gpui::ElementId::CodeLocation(*std::panic::Location::caller())
    };
    ($which:expr) => {
        gpui::ElementId::NamedChild(
            std::sync::Arc::new($crate::views::here::here!()),
            gpui::SharedString::from($which.to_string()),
        )
    };
}

pub(crate) use here;

#[cfg(test)]
mod test {
    fn made_by_a_helper(which: u64) -> gpui::ElementId {
        here!(which)
    }

    #[test]
    fn each_place_has_an_id_of_its_own() {
        let first = here!();
        let second = here!();
        let (third, fourth) = (here!(), here!());

        assert_ne!(first, second);
        assert_ne!(third, fourth);
    }

    #[test]
    fn one_place_gives_one_id_until_it_is_told_which() {
        let ids: Vec<_> = (0..2).map(|_| here!()).collect();
        assert_eq!(ids[0], ids[1]);

        assert_ne!(made_by_a_helper(1), made_by_a_helper(2));
        assert_eq!(made_by_a_helper(1), made_by_a_helper(1));
    }
}
