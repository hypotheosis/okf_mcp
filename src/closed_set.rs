//! `closed_set!`: one list per fieldless enum that feeds `ALL`, `COUNT` and
//! `index()`, behind an exhaustiveness check.

/// Gives a fieldless enum an `ALL` constant listing every variant, a `COUNT`
/// constant (the length of `ALL`) and an `index()` method (a variant's
/// position in `ALL`), all from the one list that also feeds an exhaustive
/// `match`: a variant added to the enum but not to the list fails to compile
/// ("non-exhaustive patterns"), so `ALL`, `COUNT` and `index()` cannot miss
/// one. The list's order is `ALL`'s order and need not be the enum's
/// declaration order. `Metrics::new` walks these lists to pre-register every
/// series of a closed-set counter at 0, and sized arrays take `COUNT` and
/// `index()` so they cannot drift from the enum.
///
/// ```
/// # use okf_mcp::closed_set;
/// #[derive(Clone, Copy)]
/// enum Outcome { Ok, Error }
/// closed_set!(Outcome: Error, Ok);
/// assert_eq!(Outcome::COUNT, 2);
/// assert_eq!(Outcome::Error.index(), 0);
/// assert_eq!(Outcome::Ok.index(), 1);
/// ```
///
/// A list that misses a variant does not compile:
///
/// ```compile_fail,E0004
/// # use okf_mcp::closed_set;
/// #[derive(Clone, Copy)]
/// enum Outcome { Ok, Error, Skipped }
/// closed_set!(Outcome: Ok, Error);
/// ```
#[macro_export]
macro_rules! closed_set {
    (@unit $variant:ident) => {
        ()
    };
    // Builds `match $scrutinee { Ty::A => 0, Ty::B => 1, .. }` one variant at
    // a time: `$arms` collects the finished arms and `$before` the variants
    // already seen, whose count is the next arm's position.
    (@index $scrutinee:expr, $ty:ident, [$($arms:tt)*], [$($before:ident),*];) => {
        match $scrutinee { $($arms)* }
    };
    (
        @index $scrutinee:expr, $ty:ident, [$($arms:tt)*], [$($before:ident),*];
        $head:ident $(, $tail:ident)*
    ) => {
        $crate::closed_set!(
            @index $scrutinee, $ty,
            [$($arms)* $ty::$head => <[()]>::len(&[$($crate::closed_set!(@unit $before)),*]),],
            [$($before,)* $head];
            $($tail),*
        )
    };
    ($ty:ident: $($variant:ident),+ $(,)?) => {
        #[allow(dead_code, reason = "a set may not use every generated item")]
        impl $ty {
            /// Every variant, in the list's order.
            pub const ALL: [Self; <[()]>::len(&[$($crate::closed_set!(@unit $variant)),+])] =
                [$(Self::$variant),+];

            /// How many variants there are: the length of [`Self::ALL`].
            pub const COUNT: usize = Self::ALL.len();

            /// This variant's position in [`Self::ALL`].
            pub const fn index(self) -> usize {
                $crate::closed_set!(@index self, $ty, [], []; $($variant),+)
            }
        }

        // Never called: its `match` must name every variant, so the list
        // above is the whole enum. (Rust novices: a `match` without a `_`
        // arm must cover every variant, or it does not compile.)
        const _: fn($ty) = |variant| match variant {
            $($ty::$variant => ()),+
        };
    };
}

#[cfg(test)]
mod tests {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Shade {
        Dark,
        Mid,
        Light,
    }

    // Listed out of declaration order on purpose: the list's order wins.
    closed_set!(Shade: Light, Dark, Mid);

    #[test]
    fn all_follows_the_list_and_count_is_its_length() {
        assert_eq!(Shade::ALL, [Shade::Light, Shade::Dark, Shade::Mid]);
        assert_eq!(Shade::COUNT, 3);
    }

    #[test]
    fn index_is_the_position_in_all() {
        for (position, shade) in Shade::ALL.into_iter().enumerate() {
            assert_eq!(shade.index(), position);
        }
    }

    #[test]
    fn index_works_in_const_context() {
        const LIGHT: usize = Shade::Light.index();
        assert_eq!(LIGHT, 0);
    }

    #[test]
    fn every_real_set_indexes_into_its_own_all() {
        use crate::store::settings::SettingKey;
        use crate::store::unlocks::Category;
        use crate::telemetry::otlp::{FailureReason, Signal};
        for (position, key) in SettingKey::ALL.into_iter().enumerate() {
            assert_eq!(key.index(), position);
        }
        for (position, category) in Category::ALL.into_iter().enumerate() {
            assert_eq!(category.index(), position);
        }
        assert_eq!(Signal::ALL.map(Signal::index), [0, 1, 2]);
        assert_eq!(FailureReason::ALL.map(FailureReason::index), [0, 1, 2, 3]);
    }
}
