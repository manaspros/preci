pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

pub fn clamp_percent(n: i32) -> i32 {
    n.clamp(0, 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(2, 3), 5);
    }

    #[test]
    fn clamps() {
        assert_eq!(clamp_percent(150), 100);
    }
}
