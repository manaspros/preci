import js from "@eslint/js";
import tseslint from "typescript-eslint";

export default [
  { ignores: ["node_modules/", ".preci/"] },
  js.configs.recommended,
  tseslint.configs.base,
  {
    files: ["**/*.ts"],
    rules: {
      "no-undef": "off",
      "no-unused-vars": "error",
    },
  },
];
