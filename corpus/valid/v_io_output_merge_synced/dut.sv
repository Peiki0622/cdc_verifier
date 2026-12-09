module v_io_output_merge_synced (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       flag_in_a,
    input  logic       flag_in_b,
    input  logic [1:0] lane_a,
    input  logic [1:0] lane_b,
    output logic       irq_b,
    output logic [3:0] split_lanes
);
    logic flag_a, flag_b, a_s1, a_s2;
    logic [1:0] qa, qb;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin flag_a <= 1'b0; qa <= 2'b00; end
        else        begin flag_a <= flag_in_a; qa <= lane_a; end
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin flag_b <= 1'b0; a_s1 <= 1'b0; a_s2 <= 1'b0; qb <= 2'b00; end
        else        begin flag_b <= flag_in_b; a_s1 <= flag_a; a_s2 <= a_s1; qb <= lane_b; end
    end

    assign irq_b       = a_s2 | flag_b;
    assign split_lanes = {qa, qb};
endmodule
