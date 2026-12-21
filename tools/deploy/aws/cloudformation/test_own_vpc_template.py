"""
memstore-own-vpc.yaml (own_vpc_template.py): memstore.yaml with VPC and subnet pickers. Each edit applies to the
template as it is, SubnetIds (a list there) is joined wherever memstore.yaml uses it as text, and nothing else differs.
Standard library only.
"""

import os
import re
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import own_vpc_template as o  # noqa: E402

TEMPLATE = open(os.path.join(HERE, "memstore.yaml")).read()


class OwnVpcTemplate(unittest.TestCase):
    def setUp(self):
        self.out = o.own_vpc(TEMPLATE)

    def test_the_vpc_and_subnets_are_pickers_with_no_default(self):
        vpc = re.search(r"(?m)^  VpcId:\n((?:    .*\n)+)", self.out).group(1)
        subnets = re.search(r"(?m)^  SubnetIds:\n((?:    .*\n)+)", self.out).group(1)
        self.assertIn("Type: AWS::EC2::VPC::Id", vpc)
        self.assertIn("Type: List<AWS::EC2::Subnet::Id>", subnets)
        for block in (vpc, subnets):
            self.assertNotIn("Default:", block)
            self.assertNotIn("AllowedPattern:", block)

    def test_subnet_ids_are_only_used_joined_or_in_the_rule(self):
        uses = [line.strip() for line in self.out.splitlines() if re.search(r"Ref SubnetIds\b|Ref: SubnetIds\b", line)]
        self.assertEqual(uses, ['SubnetIds: !Join [",", !Ref SubnetIds]'])
        self.assertIn('Fn::ValueOfAll: ["AWS::EC2::Subnet::Id", VpcId]', self.out)

    def test_no_rule_is_left_about_an_empty_vpc(self):
        self.assertNotIn("OwnVpcHasSubnets", self.out)
        self.assertNotIn("SubnetsAreForOwnVpc", self.out)

    def test_nothing_else_changes(self):
        # Every resource, condition and output is memstore.yaml's: only parameters, rules and Preflight's input differ.
        after = lambda t: t[t.index("\nConditions:"):].replace('!Join [",", !Ref SubnetIds]', "!Ref SubnetIds")
        self.assertEqual(after(self.out), after(TEMPLATE))

    def test_a_template_the_edits_no_longer_fit_writes_nothing(self):
        with self.assertRaises(SystemExit):
            o.own_vpc(TEMPLATE.replace("  OwnVpcHasSubnets:", "  OwnVpcNeedsSubnets:"))


if __name__ == "__main__":
    unittest.main()
