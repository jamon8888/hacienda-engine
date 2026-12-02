require_relative "../lib/hacienda/version"

RSpec.describe Hacienda::VERSION do
  it "matches the generated gemspec version" do
    spec = Gem::Specification.load(File.expand_path("../hacienda.gemspec", __dir__))
    expect(Hacienda::VERSION).to eq(spec.version.to_s)
  end
end
